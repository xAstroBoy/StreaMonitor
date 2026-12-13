//! Explorer context-menu integration ("Sort with Sorter"), same HKCU keys
//! and command lines as the original. Non-Windows builds get inert stubs.

pub const MENU_TEXT: &str = "Sort with Sorter";
pub const KEY_DIR: &str = r"Software\Classes\Directory\shell\Sorter";
pub const KEY_BACKGROUND: &str = r"Software\Classes\Directory\Background\shell\Sorter";

/// Registry command line: `"<exe>" "<placeholder>"`.
pub fn menu_command(exe: &str, placeholder: &str) -> String {
    format!("\"{exe}\" \"{placeholder}\"")
}

#[cfg(windows)]
mod imp {
    use super::*;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
    use winreg::RegKey;

    pub fn is_installed() -> bool {
        RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(KEY_DIR, KEY_READ).is_ok()
    }

    pub fn install() -> bool {
        let Ok(exe) = std::env::current_exe() else { return false };
        let exe = exe.to_string_lossy().into_owned();
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let mut ok = true;
        // Right-click ON a folder (%1) and INSIDE a folder (%V).
        for (key, arg) in [(KEY_DIR, "%1"), (KEY_BACKGROUND, "%V")] {
            match hkcu.create_subkey(key) {
                Ok((k, _)) => {
                    ok &= k.set_value("", &MENU_TEXT).is_ok();
                    ok &= k.set_value("Icon", &exe).is_ok();
                }
                Err(_) => ok = false,
            }
            match hkcu.create_subkey(format!(r"{key}\command")) {
                Ok((k, _)) => ok &= k.set_value("", &menu_command(&exe, arg)).is_ok(),
                Err(_) => ok = false,
            }
        }
        ok
    }

    pub fn uninstall() {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        for key in [KEY_DIR, KEY_BACKGROUND] {
            let _ = hkcu.delete_subkey(format!(r"{key}\command"));
            let _ = hkcu.delete_subkey(key);
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn is_installed() -> bool {
        false
    }
    pub fn install() -> bool {
        false
    }
    pub fn uninstall() {}
}

pub use imp::{install, is_installed, uninstall};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_format() {
        assert_eq!(menu_command(r"C:\T\Sorter.exe", "%1"), r#""C:\T\Sorter.exe" "%1""#);
        assert_eq!(menu_command(r"C:\T\Sorter.exe", "%V"), r#""C:\T\Sorter.exe" "%V""#);
    }
}
