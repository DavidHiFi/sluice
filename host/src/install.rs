use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW, RegSetValueExW,
    RegDeleteKeyValueW, RegDeleteKeyW, RegGetValueW, RegOpenKeyExW, RegQueryInfoKeyW, RRF_RT_REG_SZ,
};
use windows::core::PCWSTR;

use crate::ids::{CHROMIUM_EXTENSION_ID, FIREFOX_EXTENSION_ID, HOST_NAME};

// Helium reads its own vendor key; the plain Chromium key covers other ungoogled builds.
const CHROMIUM_KEYS: [&str; 5] =
    ["Software\\Microsoft\\Edge", "Software\\Google\\Chrome", "Software\\BraveSoftware\\Brave-Browser", "Software\\Chromium", "Software\\imput\\Helium"];
const FIREFOX_KEY: &str = "Software\\Mozilla";

pub fn data_dir() -> Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").ok_or_else(|| anyhow!("LOCALAPPDATA is not set"))?;
    Ok(PathBuf::from(base).join("Sluice"))
}

fn manifest_dir() -> Result<PathBuf> {
    Ok(data_dir()?.join("native-messaging"))
}

pub fn chromium_manifest(host_exe: &Path, extension_id: &str) -> Value {
    json!({
        "name": HOST_NAME,
        "description": "Sluice",
        "path": host_exe.to_string_lossy(),
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{extension_id}/")],
    })
}

pub fn firefox_manifest(host_exe: &Path, extension_id: &str) -> Value {
    json!({
        "name": HOST_NAME,
        "description": "Sluice",
        "path": host_exe.to_string_lossy(),
        "type": "stdio",
        "allowed_extensions": [extension_id],
    })
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn set_default_value(subkey: &str, value: &str) -> Result<()> {
    let key_name = wide(subkey);
    let data = wide(value);
    let bytes: Vec<u8> = data.iter().flat_map(|u| u.to_le_bytes()).collect();
    let mut key = HKEY::default();
    unsafe {
        RegCreateKeyExW(HKEY_CURRENT_USER, PCWSTR(key_name.as_ptr()), None, PCWSTR::null(), REG_OPTION_NON_VOLATILE, KEY_WRITE, None, &mut key, None)
            .ok()
            .with_context(|| format!("could not create HKCU\\{subkey}"))?;
        let set = RegSetValueExW(key, PCWSTR::null(), None, REG_SZ, Some(&bytes));
        let _ = RegCloseKey(key);
        set.ok().with_context(|| format!("could not write HKCU\\{subkey}"))?;
    }
    Ok(())
}

fn set_value(subkey: &str, name: &str, value: &str) -> Result<()> {
    let key_name = wide(subkey);
    let data = wide(value);
    let bytes: Vec<u8> = data.iter().flat_map(|u| u.to_le_bytes()).collect();
    let mut key = HKEY::default();
    unsafe {
        RegCreateKeyExW(HKEY_CURRENT_USER, PCWSTR(key_name.as_ptr()), None, PCWSTR::null(), REG_OPTION_NON_VOLATILE, KEY_WRITE, None, &mut key, None)
            .ok()
            .with_context(|| format!("could not create HKCU\\{subkey}"))?;
        let set = RegSetValueExW(key, PCWSTR(wide(name).as_ptr()), None, REG_SZ, Some(&bytes));
        let _ = RegCloseKey(key);
        set.ok().with_context(|| format!("could not write HKCU\\{subkey}\\{name}"))?;
    }
    Ok(())
}

const MAGNET: &str = r"Software\Classes\magnet";
const COMMAND: &str = r"Software\Classes\magnet\shell\open\command";

fn magnet_command() -> Result<String> {
    Ok(format!("\"{}\" \"%1\"", data_dir()?.join("bin").join("sluice.exe").display()))
}

/// Leave both per-user and system-wide magnet handlers alone.
pub fn register_magnet_handler() -> Result<()> {
    let mut key = HKEY::default();
    unsafe {
        let status = RegOpenKeyExW(HKEY_CLASSES_ROOT, windows::core::w!("magnet"), None, KEY_READ, &mut key);
        if status.is_ok() {
            let _ = RegCloseKey(key);
            return Ok(());
        }
        if status != windows::Win32::Foundation::ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
    }
    set_default_value(MAGNET, "URL:Magnet link")?;
    set_value(MAGNET, "URL Protocol", "")?;
    set_default_value(COMMAND, &magnet_command()?)
}

/// The user may have switched apps since installing. Only remove unchanged values.
fn remove_if_ours(subkey: &str, name: &str, expected: &str) -> bool {
    let (path, value) = (wide(subkey), wide(name));
    let (path, value) = (PCWSTR(path.as_ptr()), PCWSTR(value.as_ptr()));
    let mut buf = vec![0u16; 32768];
    let mut size = (buf.len() * 2) as u32;
    unsafe {
        let status = RegGetValueW(HKEY_CURRENT_USER, path, value, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut size));
        if status.is_err() || buf[..size as usize / 2] != wide(expected) {
            return false;
        }
        RegDeleteKeyValueW(HKEY_CURRENT_USER, path, value).is_ok()
    }
}

fn remove_empty_key(subkey: &str) {
    let path = wide(subkey);
    let path = PCWSTR(path.as_ptr());
    let mut key = HKEY::default();
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, path, None, KEY_READ, &mut key).is_err() {
            return;
        }
        let (mut children, mut values) = (0, 0);
        let status = RegQueryInfoKeyW(key, None, None, None, Some(&mut children), None, None, Some(&mut values), None, None, None, None);
        let _ = RegCloseKey(key);
        if status.is_ok() && children == 0 && values == 0 {
            let _ = RegDeleteKeyW(HKEY_CURRENT_USER, path);
        }
    }
}

fn host_keys() -> Vec<(String, bool)> {
    let mut keys: Vec<(String, bool)> = CHROMIUM_KEYS.iter().map(|k| (format!("{k}\\NativeMessagingHosts\\{HOST_NAME}"), false)).collect();
    keys.push((format!("{FIREFOX_KEY}\\NativeMessagingHosts\\{HOST_NAME}"), true));
    keys
}

fn chromium_path(dir: &Path) -> PathBuf {
    dir.join(format!("{HOST_NAME}.chromium.json"))
}

fn firefox_path(dir: &Path) -> PathBuf {
    dir.join(format!("{HOST_NAME}.firefox.json"))
}

pub fn install() -> Result<()> {
    let exe = std::env::current_exe()?;
    let dir = manifest_dir()?;
    std::fs::create_dir_all(&dir)?;
    let chromium = chromium_path(&dir);
    let firefox = firefox_path(&dir);
    std::fs::write(&chromium, serde_json::to_vec_pretty(&chromium_manifest(&exe, CHROMIUM_EXTENSION_ID))?)?;
    std::fs::write(&firefox, serde_json::to_vec_pretty(&firefox_manifest(&exe, FIREFOX_EXTENSION_ID))?)?;
    for (key, is_firefox) in host_keys() {
        let file = if is_firefox { &firefox } else { &chromium };
        set_default_value(&key, &file.to_string_lossy())?;
    }
    register_magnet_handler()?;
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let dir = manifest_dir()?;
    for (key, is_firefox) in host_keys() {
        let file = if is_firefox { firefox_path(&dir) } else { chromium_path(&dir) };
        if remove_if_ours(&key, "", &file.to_string_lossy()) {
            remove_empty_key(&key);
        }
    }
    if remove_if_ours(COMMAND, "", &magnet_command()?) {
        remove_if_ours(MAGNET, "", "URL:Magnet link");
        remove_if_ours(MAGNET, "URL Protocol", "");
        for key in [COMMAND, r"Software\Classes\magnet\shell\open", r"Software\Classes\magnet\shell", MAGNET] {
            remove_empty_key(key);
        }
    }
    let _ = std::fs::remove_file(chromium_path(&dir));
    let _ = std::fs::remove_file(firefox_path(&dir));
    let _ = std::fs::remove_dir(&dir);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifests_carry_the_right_origins() {
        let exe = Path::new("C:\\Apps\\sluice-host.exe");
        let chromium = chromium_manifest(exe, "abcdefgh");
        assert_eq!(chromium["allowed_origins"][0], "chrome-extension://abcdefgh/");
        assert_eq!(chromium["path"], "C:\\Apps\\sluice-host.exe");
        assert_eq!(chromium["type"], "stdio");
        assert!(chromium.get("allowed_extensions").is_none());
        let firefox = firefox_manifest(exe, FIREFOX_EXTENSION_ID);
        assert_eq!(firefox["allowed_extensions"][0], "sdm@seamless.local");
        assert!(firefox.get("allowed_origins").is_none());
    }

    #[test]
    fn registry_paths_cover_every_browser() {
        let keys = host_keys();
        assert_eq!(keys.len(), 6);
        assert!(keys.iter().all(|(k, _)| k.ends_with("NativeMessagingHosts\\com.seamless.download_manager")));
        assert_eq!(keys.iter().filter(|(_, firefox)| *firefox).count(), 1);
    }
}
