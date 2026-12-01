//! Registers the current executable for the current user's Windows logon.
//!
//! Only an explicit UI action should call `set_enabled`. A Run entry is not
//! the same as Windows allowing it to launch (e.g. via Task Manager).

use std::{
    env, io,
    mem::{size_of, size_of_val},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr,
};

use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, WIN32_ERROR},
    System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE,
        REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE,
    },
};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "Huaji";
pub const ARG: &str = "--startup";
// The Run command line may contain at most 260 UTF-16 units, excluding the storage NUL.
const MAX_COMMAND_UNITS: usize = 260;
const UNIT_BYTES: usize = size_of::<u16>();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Off,
    On,
    Outdated,
}

pub fn status() -> Result<State, String> {
    let Some(key) = RunKey::open(KEY_QUERY_VALUE)? else {
        return Ok(State::Off);
    };
    let name = wide_z(VALUE_NAME);
    let mut kind = 0;
    let mut data = [0u16; MAX_COMMAND_UNITS + 1];
    let mut bytes = size_of_val(&data) as u32;
    let result = unsafe {
        RegQueryValueExW(
            key.0,
            name.as_ptr(),
            ptr::null(),
            &mut kind,
            data.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    match result {
        ERROR_FILE_NOT_FOUND => Ok(State::Off),
        ERROR_MORE_DATA => Ok(State::Outdated),
        ERROR_SUCCESS => Ok(compare_entry(&current_exe()?, kind, bytes as usize, &data)),
        code => Err(registry_error("无法读取登录自启动项", code)),
    }
}

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    let name = wide_z(VALUE_NAME);
    if enabled {
        // Validate before creating/opening the key for writes.
        let command = command_for(&current_exe()?)?;
        let key = RunKey::create_for_write()?;
        let result = unsafe {
            RegSetValueExW(
                key.0,
                name.as_ptr(),
                0,
                REG_SZ,
                command.as_ptr().cast(),
                (command.len() * UNIT_BYTES) as u32,
            )
        };
        if result != ERROR_SUCCESS {
            return Err(registry_error("无法启用登录自启动", result));
        }
    } else if let Some(key) = RunKey::open(KEY_SET_VALUE)? {
        // Delete only our value, never the Run key or any StartupApproved data.
        let result = unsafe { RegDeleteValueW(key.0, name.as_ptr()) };
        if !matches!(result, ERROR_SUCCESS | ERROR_FILE_NOT_FOUND) {
            return Err(registry_error("无法关闭登录自启动", result));
        }
    }
    Ok(())
}

struct RunKey(HKEY);

impl RunKey {
    fn open(access: REG_SAM_FLAGS) -> Result<Option<Self>, String> {
        let path = wide_z(RUN_KEY);
        let mut key = ptr::null_mut();
        let result =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, access, &mut key) };
        match result {
            ERROR_SUCCESS => Ok(Some(Self(key))),
            ERROR_FILE_NOT_FOUND => Ok(None),
            code => Err(registry_error("无法打开当前用户的登录自启动项", code)),
        }
    }

    fn create_for_write() -> Result<Self, String> {
        if let Some(key) = Self::open(KEY_SET_VALUE)? {
            return Ok(key);
        }
        let path = wide_z(RUN_KEY);
        let mut key = ptr::null_mut();
        let result = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                path.as_ptr(),
                0,
                ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                ptr::null(),
                &mut key,
                ptr::null_mut(),
            )
        };
        if result == ERROR_SUCCESS {
            Ok(Self(key))
        } else {
            Err(registry_error(
                "无法打开或创建当前用户的登录自启动项",
                result,
            ))
        }
    }
}

impl Drop for RunKey {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.0) };
    }
}

fn current_exe() -> Result<PathBuf, String> {
    env::current_exe().map_err(|error| format!("无法获取划迹程序路径：{error}"))
}

fn command_for(exe: &Path) -> Result<Vec<u16>, String> {
    let path = exe.as_os_str().encode_wide();
    let quote = u16::from(b'"');
    if !exe.is_absolute() || path.clone().any(|ch| ch == 0 || ch == quote) {
        return Err("划迹程序路径无效，无法登记登录自启动。".into());
    }
    let mut command: Vec<u16> = std::iter::once(quote)
        .chain(path)
        .chain([quote, u16::from(b' ')])
        .chain(ARG.encode_utf16())
        .collect();
    if command.len() > MAX_COMMAND_UNITS {
        return Err(
            "登录自启动命令超过 260 个 UTF-16 代码单元，请将划迹移到路径较短的目录。".into(),
        );
    }
    command.push(0);
    Ok(command)
}

fn compare_entry(exe: &Path, kind: REG_VALUE_TYPE, bytes: usize, data: &[u16]) -> State {
    if kind == REG_SZ
        && bytes.is_multiple_of(UNIT_BYTES)
        && data
            .get(..bytes / UNIT_BYTES)
            .is_some_and(|stored| command_for(exe).is_ok_and(|expected| stored == expected))
    {
        State::On
    } else {
        State::Outdated
    }
}

fn wide_z(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn registry_error(action: &str, code: WIN32_ERROR) -> String {
    format!("{action}：{}", io::Error::from_raw_os_error(code as i32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Registry::REG_EXPAND_SZ;

    #[test]
    fn quotes_absolute_unicode_path_and_uses_fixed_startup_arg() {
        let exe = Path::new(r"B:\文档\鼠标 手势\划迹🚀.exe");
        let command = command_for(exe).unwrap();
        assert_eq!(
            command,
            wide_z(r#""B:\文档\鼠标 手势\划迹🚀.exe" --startup"#)
        );
        assert!(command_for(Path::new(r"B:Huaji.exe")).is_err());
        assert!(command_for(Path::new("B:\\bad\"name.exe")).is_err());
        assert!(command_for(Path::new("B:\\bad\0name.exe")).is_err());
    }

    #[test]
    fn enforces_limit_in_utf16_including_quotes_and_argument() {
        // 240 for the emoji, 3 for `B:\`, 5 for `a.exe`, 12 for quotes/space/argument.
        let exact = format!(r"B:\{}a.exe", "🚀".repeat(120));
        assert_eq!(
            command_for(Path::new(&exact)).unwrap().len(),
            MAX_COMMAND_UNITS + 1
        );
        let overflow = format!(r"B:\{}ab.exe", "🚀".repeat(120));
        assert!(command_for(Path::new(&overflow)).is_err());
    }

    #[test]
    fn classifies_current_moved_and_malformed_entries_without_registry() {
        let exe = Path::new(r"B:\新版 划迹\Huaji.exe");
        let command = command_for(exe).unwrap();
        let bytes = size_of_val(command.as_slice());
        assert_eq!(compare_entry(exe, REG_SZ, bytes, &command), State::On);
        assert_eq!(
            compare_entry(Path::new(r"B:\另一目录\Huaji.exe"), REG_SZ, bytes, &command),
            State::Outdated
        );
        let no_arg = wide_z(r#""B:\新版 划迹\Huaji.exe""#);
        assert_eq!(
            compare_entry(exe, REG_SZ, size_of_val(no_arg.as_slice()), &no_arg),
            State::Outdated
        );
        for (kind, count) in [
            (REG_EXPAND_SZ, bytes),
            (REG_SZ, bytes - 1),
            (REG_SZ, bytes - UNIT_BYTES),
            (REG_SZ, bytes + UNIT_BYTES),
        ] {
            assert_eq!(compare_entry(exe, kind, count, &command), State::Outdated);
        }
    }
}
