#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
const CREATE_NO_WINDOW: u32 = 0x08000000;
use tauri::Manager;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Instance {
    pub id: String,
    pub name: String,
    pub version: String,
    pub loader: String,
    pub ram_mb: u32,
    pub mods: Vec<String>,
    pub last_played: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JavaRuntime {
    pub major: u32,
    pub path: String,
}

fn data_dir() -> PathBuf {
    let base = dirs::data_dir().unwrap_or_else(|| PathBuf::from("."));
    let dir = base.join("koch-launcher");
    let _ = fs::create_dir_all(&dir);
    dir
}

fn instances_file() -> PathBuf {
    data_dir().join("instances.json")
}

pub fn recommended_java(version: &str) -> u32 {
    if version.starts_with("26.") {
        25
    } else if version.starts_with("1.21") || version == "1.20.5" || version == "1.20.6" {
        21
    } else if version.starts_with("1.18") || version.starts_with("1.19") || version.starts_with("1.20") {
        17
    } else if version.starts_with("1.17") {
        16
    } else {
        8
    }
}

async fn download_if_missing(client: &reqwest::Client, url: &str, dest: &Path) -> Result<(), String> {
    if dest.exists() {
        if let Ok(m) = fs::metadata(dest) {
            if m.len() > 0 {
                return Ok(());
            }
        }
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Download failed ({url}): {e}"))?
        .error_for_status()
        .map_err(|e| format!("HTTP error ({url}): {e}"))?;
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("Read bytes failed ({url}): {e}"))?;
    fs::write(dest, &bytes).map_err(|e| e.to_string())
}


fn extract_natives_from_jar(jar_path: &Path, natives_dir: &Path) {
    let Ok(file) = fs::File::open(jar_path) else { return };
    let Ok(mut archive) = zip::ZipArchive::new(file) else { return };
    for i in 0..archive.len() {
        let Ok(mut entry) = archive.by_index(i) else { continue };
        let name = entry.name().to_string();
        if entry.is_dir() || name.starts_with("META-INF/") {
            continue;
        }
        let lower = name.to_lowercase();
        if lower.ends_with(".dll") || lower.ends_with(".so") || lower.ends_with(".dylib") {
            let Some(file_name) = Path::new(&name).file_name() else { continue };
            let out_path = natives_dir.join(file_name);
            if !out_path.exists() {
                if let Ok(mut out_file) = fs::File::create(&out_path) {
                    let _ = std::io::copy(&mut entry, &mut out_file);
                }
            }
        }
    }
}

fn rule_allows_windows(lib: &serde_json::Value) -> bool {
    let Some(rules) = lib["rules"].as_array() else {
        return true;
    };
    let mut allowed = false;
    for rule in rules {
        let action = rule["action"].as_str().unwrap_or("allow");
        let os_match = match rule.get("os") {
            None => true,
            Some(os) => {
                let name_ok = os["name"].as_str().map(|n| n == "windows").unwrap_or(true);
                let arch_ok = os["arch"].as_str().map(|a| a == "x64" || a == "amd64" || a == "x86_64").unwrap_or(true);
                name_ok && arch_ok
            }
        };
        if os_match {
            allowed = action == "allow";
        }
    }
    allowed
}

fn find_java_exe(dir: &Path) -> Option<PathBuf> {
    let exe_name = if cfg!(windows) { "javaw.exe" } else { "java" };
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(entries) = fs::read_dir(&cur) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().and_then(|n| n.to_str()) == Some(exe_name) {
                if path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()) == Some("bin") {
                    return Some(path);
                }
            }
        }
    }
    None
}

async fn ensure_java_runtime(client: &reqwest::Client, java_major: u32) -> Result<PathBuf, String> {
    let rt_dir = data_dir().join("runtimes").join(format!("java-{java_major}"));
    if let Some(existing) = find_java_exe(&rt_dir) {
        return Ok(existing);
    }
    fs::create_dir_all(&rt_dir).map_err(|e| e.to_string())?;

    // Adoptium Temurin official API v3 (Windows x64 portable JRE zip)
    let api_url = format!(
        "https://api.adoptium.net/v3/binary/latest/{java_major}/ga/windows/x64/jre/hotspot/normal/eclipse?project=jdk"
    );
    let zip_path = rt_dir.join(format!("temurin-{java_major}.zip"));
    let bytes = client
        .get(&api_url)
        .send()
        .await
        .map_err(|e| format!("Не удалось скачать Java {java_major}: {e}"))?
        .error_for_status()
        .map_err(|e| format!("Java {java_major} HTTP ошибка: {e}"))?
        .bytes()
        .await
        .map_err(|e| format!("Ошибка загрузки Java {java_major}: {e}"))?;
    fs::write(&zip_path, &bytes).map_err(|e| e.to_string())?;

    // Extract JRE zip
    let file = fs::File::open(&zip_path).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("Ошибка распаковки Java: {e}"))?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        let Some(rel_path) = entry.enclosed_name().map(|p| p.to_path_buf()) else { continue };
        let out_path = rt_dir.join(rel_path);
        if entry.is_dir() {
            let _ = fs::create_dir_all(&out_path);
        } else {
            if let Some(parent) = out_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let mut out_file = fs::File::create(&out_path).map_err(|e| e.to_string())?;
            std::io::copy(&mut entry, &mut out_file).map_err(|e| e.to_string())?;
        }
    }
    let _ = fs::remove_file(&zip_path);

    find_java_exe(&rt_dir)
        .ok_or_else(|| format!("Java {java_major} скачана, но java.exe не найден в {}", rt_dir.display()))
}

#[tauri::command]
fn list_instances() -> Vec<Instance> {
    let path = instances_file();
    if let Ok(content) = fs::read_to_string(path) {
        if let Ok(items) = serde_json::from_str::<Vec<Instance>>(&content) {
            return items;
        }
    }
    Vec::new()
}

#[tauri::command]
fn save_instances(instances: Vec<Instance>) -> Result<(), String> {
    let json = serde_json::to_string_pretty(&instances).map_err(|e| e.to_string())?;
    fs::write(instances_file(), json).map_err(|e| e.to_string())
}

#[tauri::command]
async fn fetch_modrinth_search(
    query: String,
    project_type: String,
    version: Option<String>,
    index: Option<String>,
) -> Result<serde_json::Value, String> {
    let mut facets: Vec<Vec<String>> = vec![vec![format!("project_type:{project_type}")]];
    if let Some(v) = version {
        if !v.trim().is_empty() {
            facets.push(vec![format!("versions:{v}")]);
        }
    }
    let facets_json = serde_json::to_string(&facets).map_err(|e| e.to_string())?;
    let client = reqwest::Client::builder()
        .user_agent("koch-launcher/0.2.0")
        .build()
        .map_err(|e| e.to_string())?;

    let resp = client
        .get("https://api.modrinth.com/v2/search")
        .query(&[
            ("query", query.as_str()),
            ("limit", "20"),
            ("index", index.as_deref().unwrap_or("relevance")),
            ("facets", facets_json.as_str()),
        ])
        .send()
        .await
        .map_err(|e| e.to_string())?;

    resp.json::<serde_json::Value>()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn fetch_supported_versions() -> Result<Vec<String>, String> {
    let url = "https://launchermeta.mojang.com/mc/game/version_manifest_v2.json";
    let body: serde_json::Value = reqwest::get(url)
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;

    let versions = body["versions"]
        .as_array()
        .ok_or("Invalid manifest format")?
        .iter()
        .filter_map(|v| {
            let id = v["id"].as_str()?;
            let kind = v["type"].as_str()?;
            if kind == "release" {
                Some(id.to_string())
            } else {
                None
            }
        })
        .collect();
    Ok(versions)
}

#[tauri::command]
fn detect_java_runtimes() -> Vec<JavaRuntime> {
    let mut found = Vec::new();
    let mut jc = Command::new("java");
    jc.arg("-version");
    #[cfg(windows)]
    jc.creation_flags(CREATE_NO_WINDOW);
    if let Ok(output) = jc.output() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let major = if stderr.contains("\"25") {
            25
        } else if stderr.contains("\"21") {
            21
        } else if stderr.contains("\"17") {
            17
        } else if stderr.contains("\"16") {
            16
        } else if stderr.contains("1.8") {
            8
        } else {
            0
        };
        found.push(JavaRuntime {
            major,
            path: "java".into(),
        });
    }
    found
}

#[tauri::command]
async fn launch_instance(app: tauri::AppHandle, instance: Instance, nickname: String) -> Result<String, String> {
    let java_ver = recommended_java(&instance.version);
    let root = data_dir();
    let inst_dir = root.join("instances").join(&instance.id);
    let mods_dir = inst_dir.join("mods");
    let libs_dir = root.join("libraries");
    let versions_dir = root.join("versions").join(&instance.version);
    let assets_dir = root.join("assets");
    let natives_dir = versions_dir.join("natives");

    fs::create_dir_all(&mods_dir).map_err(|e| e.to_string())?;
    fs::create_dir_all(&versions_dir).map_err(|e| e.to_string())?;
    fs::create_dir_all(&natives_dir).map_err(|e| e.to_string())?;

    // Always auto-install bundled built-in koch-badge.jar for Fabric instances
    if instance.loader.eq_ignore_ascii_case("fabric") {
        if let Ok(res_dir) = app.path().resource_dir() {
            let bundled = res_dir.join("resources").join("koch-badge.jar");
            if bundled.exists() {
                let _ = fs::copy(bundled, mods_dir.join("koch-badge.jar"));
            }
        }
    }

    let client = reqwest::Client::builder()
        .user_agent("koch-launcher/0.3.0")
        .build()
        .map_err(|e| e.to_string())?;

    // 1. Fetch official Mojang version manifest & version metadata JSON
    let ver_json_path = versions_dir.join(format!("{}.json", instance.version));
    if !ver_json_path.exists() {
        let manifest: serde_json::Value = client
            .get("https://launchermeta.mojang.com/mc/game/version_manifest_v2.json")
            .send()
            .await
            .map_err(|e| format!("Не удалось получить список версий Mojang: {e}"))?
            .json()
            .await
            .map_err(|e| e.to_string())?;

        let meta_url = manifest["versions"]
            .as_array()
            .and_then(|arr| arr.iter().find(|v| v["id"].as_str() == Some(&instance.version)))
            .and_then(|v| v["url"].as_str())
            .ok_or_else(|| format!("Версия {} не найдена в manifest Mojang", instance.version))?;

        download_if_missing(&client, meta_url, &ver_json_path).await?;
    }

    let meta_str = fs::read_to_string(&ver_json_path).map_err(|e| e.to_string())?;
    let meta: serde_json::Value = serde_json::from_str(&meta_str).map_err(|e| e.to_string())?;

    // Use exact Java major version required by Mojang metadata (critical for 1.20.5–1.21.11 & 26.x)
    let required_java = meta["javaVersion"]["majorVersion"]
        .as_u64()
        .map(|v| v as u32)
        .unwrap_or(java_ver);
    let java_exe = ensure_java_runtime(&client, required_java).await?;

    // 2. Download client.jar
    let client_jar = versions_dir.join(format!("{}.jar", instance.version));
    if let Some(jar_url) = meta["downloads"]["client"]["url"].as_str() {
        download_if_missing(&client, jar_url, &client_jar).await?;
    }

    // 3. Download required libraries, extract Windows native DLLs & build classpath
    let mut classpath: Vec<String> = Vec::new();
    if let Some(libs) = meta["libraries"].as_array() {
        for lib in libs {
            if !rule_allows_windows(lib) {
                continue;
            }
            let lib_name = lib["name"].as_str().unwrap_or("");
            if let (Some(path_rel), Some(url)) = (
                lib["downloads"]["artifact"]["path"].as_str(),
                lib["downloads"]["artifact"]["url"].as_str(),
            ) {
                let dest = libs_dir.join(path_rel);
                if download_if_missing(&client, url, &dest).await.is_ok() {
                    classpath.push(dest.to_string_lossy().to_string());
                    // Modern Minecraft (1.19+): natives-windows jars live in artifact
                    if lib_name.contains("natives-windows")
                        && !lib_name.contains("arm64")
                        && !lib_name.contains("x86")
                    {
                        extract_natives_from_jar(&dest, &natives_dir);
                    }
                }
            }
            // Legacy Minecraft (1.8–1.18): natives live under downloads.classifiers
            if let Some(win_nat) = lib["downloads"]["classifiers"]["natives-windows"].as_object() {
                if let (Some(path_rel), Some(url)) = (
                    win_nat.get("path").and_then(|v| v.as_str()),
                    win_nat.get("url").and_then(|v| v.as_str()),
                ) {
                    let dest = libs_dir.join(path_rel);
                    if download_if_missing(&client, url, &dest).await.is_ok() {
                        extract_natives_from_jar(&dest, &natives_dir);
                    }
                }
            }
        }
    }
    classpath.push(client_jar.to_string_lossy().to_string());

    // 4. Download asset index JSON + actual asset objects (panorama backgrounds, sounds, languages)
    let asset_index_id = meta["assetIndex"]["id"].as_str().unwrap_or("legacy").to_string();
    let ai_path = assets_dir.join("indexes").join(format!("{asset_index_id}.json"));
    if let Some(ai_url) = meta["assetIndex"]["url"].as_str() {
        let _ = download_if_missing(&client, ai_url, &ai_path).await;
    }
    if let Ok(ai_str) = fs::read_to_string(&ai_path) {
        if let Ok(ai_json) = serde_json::from_str::<serde_json::Value>(&ai_str) {
            if let Some(objects) = ai_json["objects"].as_object() {
                let objects_dir = assets_dir.join("objects");
                let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(24));
                let mut tasks = tokio::task::JoinSet::new();
                for (_name, obj) in objects {
                    let Some(hash) = obj["hash"].as_str() else { continue };
                    if hash.len() < 2 { continue; }
                    let prefix = &hash[0..2];
                    let dest = objects_dir.join(prefix).join(hash);
                    if dest.exists() {
                        if fs::metadata(&dest).map(|m| m.len() > 0).unwrap_or(false) {
                            continue;
                        }
                    }
                    let url = format!("https://resources.download.minecraft.net/{prefix}/{hash}");
                    let client_cl = client.clone();
                    let sem_cl = sem.clone();
                    tasks.spawn(async move {
                        let Ok(_permit) = sem_cl.acquire().await else { return };
                        let _ = download_if_missing(&client_cl, &url, &dest).await;
                    });
                }
                while tasks.join_next().await.is_some() {}
            }
        }
    }

    let main_class = meta["mainClass"]
        .as_str()
        .unwrap_or("net.minecraft.client.main.Main");

    let sep = if cfg!(windows) { ";" } else { ":" };
    let cp_joined = classpath.join(sep);

    // Offline UUID (deterministic from nickname)
    let offline_uuid = format!("00000000-0000-3000-8000-{:012x}", nickname.bytes().fold(0u64, |a, b| a.wrapping_mul(31).wrapping_add(b as u64)) & 0xffffffffffff);

    let mut cmd = Command::new(&java_exe);
    cmd.arg(format!("-Xmx{}M", instance.ram_mb))
        .arg("-XX:+UseG1GC")
        .arg(format!("-Djava.library.path={}", natives_dir.display()))
        .arg(format!("-Dorg.lwjgl.librarypath={}", natives_dir.display()))
        .arg("-Dfile.encoding=UTF-8")
        .arg("-cp")
        .arg(&cp_joined)
        .arg(main_class)
        .arg("--username").arg(&nickname)
        .arg("--version").arg(&instance.version)
        .arg("--gameDir").arg(inst_dir.display().to_string())
        .arg("--assetsDir").arg(assets_dir.display().to_string())
        .arg("--assetIndex").arg(&asset_index_id)
        .arg("--uuid").arg(&offline_uuid)
        .arg("--accessToken").arg("0")
        .arg("--userType").arg("legacy")
        .arg("--versionType").arg("release")
        .current_dir(&inst_dir);

    let log_path = inst_dir.join("latest-launch.log");
    let log_file = fs::File::create(&log_path).ok();
    let err_file = log_file.as_ref().and_then(|f| f.try_clone().ok());
    if let (Some(out), Some(err)) = (log_file, err_file) {
        cmd.stdout(Stdio::from(out)).stderr(Stdio::from(err));
    } else {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    cmd.spawn().map_err(|e| format!("Не удалось запустить java: {e}"))?;

    Ok(format!(
        "Запущен Minecraft {} ({}, Java {}, {} MB) от имени {} | лог: {}",
        instance.version, instance.loader, java_ver, instance.ram_mb, nickname, log_path.display()
    ))
}


#[tauri::command]
fn read_launch_log(instance_id: String) -> String {
    let path = data_dir().join("instances").join(instance_id).join("latest-launch.log");
    fs::read_to_string(path).unwrap_or_else(|_| "Лог пока пуст.".into())
}

fn main() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            list_instances,
            save_instances,
            fetch_modrinth_search,
            fetch_supported_versions,
            detect_java_runtimes,
            launch_instance,
            read_launch_log
        ])
        .run(tauri::generate_context!())
        .expect("error while running koch launcher");
}
