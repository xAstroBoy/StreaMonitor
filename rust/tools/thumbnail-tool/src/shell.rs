//! Windows Explorer context-menu integration ("Generate Thumbnails" on
//! folders and folder backgrounds), per-user under HKCU like the original.

pub const KEY_DIRECTORY: &str = "Software\\Classes\\Directory\\shell\\ThumbnailTool";
pub const KEY_BACKGROUND: &str = "Software\\Classes\\Directory\\Background\\shell\\ThumbnailTool";
pub const MENU_TEXT: &str = "Generate Thumbnails";

/// (registry key, placeholder argument) pairs.
pub fn entries() -> [(&'static str, &'static str); 2] {
    [(KEY_DIRECTORY, "%1"), (KEY_BACKGROUND, "%V")]
}

/// The command line stored under `...\command`.
pub fn command_line(exe: &str, arg: &str) -> String {
    format!("\"{exe}\" \"{arg}\"")
}

#[cfg(windows)]
mod imp {
    use super::*;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
    use winreg::RegKey;

    pub fn is_installed() -> bool {
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(KEY_DIRECTORY, KEY_READ)
            .is_ok()
    }

    pub fn install() -> Result<(), String> {
        let exe = std::env::current_exe()
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .into_owned();
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        for (key, arg) in entries() {
            let (k, _) = hkcu.create_subkey(key).map_err(|e| e.to_string())?;
            k.set_value("", &MENU_TEXT).map_err(|e| e.to_string())?;
            k.set_value("Icon", &exe).map_err(|e| e.to_string())?;
            let (c, _) = hkcu
                .create_subkey(format!("{key}\\command"))
                .map_err(|e| e.to_string())?;
            c.set_value("", &command_line(&exe, arg))
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn uninstall() -> Result<(), String> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let mut err = None;
        for (key, _) in entries() {
            if let Err(e) = hkcu.delete_subkey_all(key) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    err = Some(e.to_string());
                }
            }
        }
        err.map_or(Ok(()), Err)
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn is_installed() -> bool {
        false
    }
    pub fn install() -> Result<(), String> {
        Err("Shell integration is Windows-only".into())
    }
    pub fn uninstall() -> Result<(), String> {
        Err("Shell integration is Windows-only".into())
    }
}

pub use imp::{install, is_installed, uninstall};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_quotes_both_parts() {
        assert_eq!(
            command_line("C:\\Tools\\thumbnail-tool.exe", "%1"),
            "\"C:\\Tools\\thumbnail-tool.exe\" \"%1\""
        );
    }

    #[test]
    fn registers_folder_and_background() {
        let e = entries();
        assert_eq!(e[0], (KEY_DIRECTORY, "%1"));
        assert_eq!(e[1], (KEY_BACKGROUND, "%V"));
        assert!(e.iter().all(|(k, _)| k.ends_with("\\shell\\ThumbnailTool")));
    }
}
