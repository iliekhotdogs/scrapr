//! Environment variables Windows programs cannot do without.
//!
//! scrapr is often started by another program (an MCP client), and such a
//! program may pass its servers only a handful of environment variables.
//! On Windows two missing ones break things in ways that are hard to trace
//! back: without `SystemRoot` host names do not resolve, and without a
//! temp directory yt-dlp cannot unpack itself. [`missing`] names the ones
//! that are absent and what they should be, so the program can put them
//! back before it does anything else.

use std::path::PathBuf;

/// Name and value of every essential variable that is not set. Empty on
/// other systems, and on Windows when the environment is complete.
pub fn missing() -> Vec<(&'static str, PathBuf)> {
    #[cfg(windows)]
    {
        let unset = |name: &str| std::env::var_os(name).is_none_or(|v| v.is_empty());
        let mut out = Vec::new();
        if unset("SystemRoot")
            && let Some(dir) = windows_dir()
        {
            out.push(("SystemRoot", dir));
        }
        if unset("TEMP")
            && unset("TMP")
            && let Some(dir) = user_temp_dir()
        {
            out.push(("TEMP", dir.clone()));
            out.push(("TMP", dir));
        }
        out
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// The Windows directory (normally `C:\Windows`), asked of the system
/// rather than the environment.
#[cfg(windows)]
fn windows_dir() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;

    let mut buffer = [0u16; 512];
    // SAFETY: `buffer` is valid for writes of `buffer.len()` UTF-16 units,
    // which is the size passed; the call writes no more than that.
    let len =
        unsafe { GetSystemWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if len == 0 || len >= buffer.len() {
        return None;
    }
    let dir = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..len]));
    dir.is_dir().then_some(dir)
}

/// The user's own temp directory (`%LOCALAPPDATA%\Temp`), found without
/// the environment.
#[cfg(windows)]
fn user_temp_dir() -> Option<PathBuf> {
    dirs::data_local_dir()
        .map(|local| local.join("Temp"))
        .filter(|dir| dir.is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_missing_from_a_normal_environment() {
        // Tests run with the developer's (or CI's) full environment.
        let has = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        let missing = missing();
        if cfg!(windows) {
            assert_eq!(
                missing.iter().any(|(name, _)| *name == "SystemRoot"),
                !has("SystemRoot")
            );
            assert_eq!(
                missing.iter().any(|(name, _)| *name == "TEMP"),
                !has("TEMP") && !has("TMP")
            );
        } else {
            assert!(missing.is_empty());
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_system_folders_are_found_without_the_environment() {
        let windows = windows_dir().expect("the Windows directory");
        assert!(windows.join("System32").is_dir(), "{}", windows.display());
        let temp = user_temp_dir().expect("the user's temp directory");
        assert!(temp.is_dir());
    }
}
