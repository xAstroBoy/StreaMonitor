//! Windows Explorer context-menu integration (port of
//! `shell_integration.cpp`). Uses `HKCU\Software\Classes`, so no admin
//! rights are needed. Non-Windows builds get inert stubs.

/// Menu caption shown in Explorer.
pub const MENU_TEXT: &str = "Process with StripHelper (Symlinks)";

// Two entries: right-click ON a folder (%1) and INSIDE a folder (%V).
pub const REG_SHELL_KEY: &str = r"Software\Classes\Directory\shell\StripHelper";
pub const REG_COMMAND_KEY: &str = r"Software\Classes\Directory\shell\StripHelper\command";
pub const REG_BG_SHELL_KEY: &str = r"Software\Classes\Directory\Background\shell\StripHelper";
pub const REG_BG_COMMAND_KEY: &str = r"Software\Classes\Directory\Background\shell\StripHelper\command";

const LEGACY_BG_KEY: &str = r"Directory\Background\shell\MergeAllFilesSymlink";
const LEGACY_DIR_KEY: &str = r"Directory\shell\MergeAllFilesSymlink";

/// Full path of the running executable ("" when unknown).
pub fn exe_path() -> String {
    std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Registry command line: `"<exe>" --symlinks "<placeholder>"`.
pub fn menu_command(exe: &str, placeholder: &str) -> String {
    format!("\"{exe}\" --symlinks \"{placeholder}\"")
}

#[cfg(windows)]
mod imp {
    use super::*;
    use winreg::enums::{HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, KEY_READ};
    use winreg::RegKey;

    fn create_shell_entry(shell_key: &str, command_key: &str, exe: &str, placeholder: &str) -> bool {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let Ok((key, _)) = hkcu.create_subkey(shell_key) else { return false };
        let _ = key.set_value("", &MENU_TEXT);
        let _ = key.set_value("Icon", &exe);
        let Ok((cmd, _)) = hkcu.create_subkey(command_key) else { return false };
        cmd.set_value("", &menu_command(exe, placeholder)).is_ok()
    }

    fn key_exists(root: winreg::HKEY, key: &str) -> bool {
        RegKey::predef(root).open_subkey_with_flags(key, KEY_READ).is_ok()
    }

    pub fn is_shell_menu_installed() -> bool {
        key_exists(HKEY_CURRENT_USER, REG_SHELL_KEY) || key_exists(HKEY_CURRENT_USER, REG_BG_SHELL_KEY)
    }

    pub fn install_shell_menu() -> bool {
        let exe = exe_path();
        if exe.is_empty() {
            return false;
        }
        let ok1 = create_shell_entry(REG_SHELL_KEY, REG_COMMAND_KEY, &exe, "%1");
        let ok2 = create_shell_entry(REG_BG_SHELL_KEY, REG_BG_COMMAND_KEY, &exe, "%V");
        ok1 || ok2
    }

    fn delete_pair(root: winreg::HKEY, shell_key: &str) -> bool {
        let r = RegKey::predef(root);
        let _ = r.delete_subkey(format!(r"{shell_key}\command"));
        r.delete_subkey(shell_key).is_ok()
    }

    pub fn uninstall_shell_menu() -> bool {
        let a = delete_pair(HKEY_CURRENT_USER, REG_SHELL_KEY);
        let b = delete_pair(HKEY_CURRENT_USER, REG_BG_SHELL_KEY);
        a || b
    }

    /// The old Python installer registered under HKCR.
    pub fn is_legacy_menu_installed() -> bool {
        key_exists(HKEY_CLASSES_ROOT, LEGACY_BG_KEY) || key_exists(HKEY_CLASSES_ROOT, LEGACY_DIR_KEY)
    }

    /// Remove the legacy entries (HKCR: may need admin).
    pub fn uninstall_legacy_menu() -> bool {
        let a = delete_pair(HKEY_CLASSES_ROOT, LEGACY_BG_KEY);
        let b = delete_pair(HKEY_CLASSES_ROOT, LEGACY_DIR_KEY);
        a || b
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn is_shell_menu_installed() -> bool {
        false
    }
    pub fn install_shell_menu() -> bool {
        false
    }
    pub fn uninstall_shell_menu() -> bool {
        false
    }
    pub fn is_legacy_menu_installed() -> bool {
        false
    }
    pub fn uninstall_legacy_menu() -> bool {
        false
    }
}

pub use imp::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_lines() {
        assert_eq!(
            menu_command(r"C:\Tools\StripHelper.exe", "%1"),
            r#""C:\Tools\StripHelper.exe" --symlinks "%1""#
        );
        assert_eq!(menu_command("sh", "%V"), r#""sh" --symlinks "%V""#);
    }

    #[test]
    fn registry_paths() {
        assert_eq!(REG_COMMAND_KEY, format!(r"{REG_SHELL_KEY}\command"));
        assert_eq!(REG_BG_COMMAND_KEY, format!(r"{REG_BG_SHELL_KEY}\command"));
        assert!(REG_SHELL_KEY.starts_with(r"Software\Classes\Directory\shell\"));
        assert!(REG_BG_SHELL_KEY.contains(r"Directory\Background\shell"));
        assert!(!exe_path().is_empty());
    }
}
