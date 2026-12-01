//! Unicode Win32 file pickers for configuration migration. No config I/O here.

use std::{env, ffi::OsString, mem, os::windows::ffi::OsStringExt, path::PathBuf};
use windows_sys::Win32::{
    Foundation::HWND,
    UI::Controls::Dialogs::{
        CommDlgExtendedError, GetOpenFileNameW, GetSaveFileNameW, FNERR_BUFFERTOOSMALL,
        OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OFN_NOTESTFILECREATE,
        OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    },
};

pub fn open(hwnd: isize) -> Result<Option<PathBuf>, String> {
    pick(hwnd, false)
}

pub fn save(hwnd: isize) -> Result<Option<PathBuf>, String> {
    pick(hwnd, true)
}

fn pick(hwnd: isize, save: bool) -> Result<Option<PathBuf>, String> {
    let mut file = vec![0u16; 32_768];
    let filter: Vec<u16> = "JSON 文件 (*.json)\0*.json\0\0".encode_utf16().collect();
    let extension: Vec<u16> = "json\0".encode_utf16().collect();
    let (title, flags) = if save {
        for (slot, unit) in file.iter_mut().zip("Huaji-settings.json".encode_utf16()) {
            *slot = unit;
        }
        (
            "划迹 · 导出配置\0",
            OFN_OVERWRITEPROMPT | OFN_NOTESTFILECREATE,
        )
    } else {
        ("划迹 · 导入配置\0", OFN_FILEMUSTEXIST)
    };
    let title: Vec<u16> = title.encode_utf16().collect();

    // SAFETY: OPENFILENAMEW allows all unused fields to be zero/null, including
    // its optional callback. The pointed-to buffers outlive the synchronous call.
    let mut dialog: OPENFILENAMEW = unsafe { mem::zeroed() };
    dialog.lStructSize = mem::size_of::<OPENFILENAMEW>() as u32;
    dialog.hwndOwner = hwnd as HWND;
    dialog.lpstrFilter = filter.as_ptr();
    dialog.nFilterIndex = 1;
    dialog.lpstrFile = file.as_mut_ptr();
    dialog.nMaxFile = file.len() as u32;
    dialog.lpstrTitle = title.as_ptr();
    dialog.Flags = OFN_EXPLORER | OFN_HIDEREADONLY | OFN_NOCHANGEDIR | OFN_PATHMUSTEXIST | flags;
    if save {
        dialog.lpstrDefExt = extension.as_ptr();
    }

    let cwd = env::current_dir().map_err(|e| format!("无法获取当前目录：{e}"))?;
    // SAFETY: The struct fields describe valid pointers and the file buffer is writable.
    let (ok, error) = unsafe {
        let ok = if save {
            GetSaveFileNameW(&mut dialog)
        } else {
            GetOpenFileNameW(&mut dialog)
        };
        let error = if ok == 0 { CommDlgExtendedError() } else { 0 };
        (ok, error)
    };
    // The OPENFILENAMEW reference warns GetOpenFileName may ignore NOCHANGEDIR.
    // Avoid changing CWD ourselves unless the dialog changed it despite the flag.
    if env::current_dir().as_ref().ok() != Some(&cwd) {
        env::set_current_dir(&cwd).map_err(|e| format!("无法恢复当前目录：{e}"))?;
    }

    if ok == 0 {
        return match error {
            0 => Ok(None),
            FNERR_BUFFERTOOSMALL => Err("所选文件路径过长".into()),
            _ => Err(format!("文件对话框失败（错误码 0x{error:04X}）")),
        };
    }
    let end = file
        .iter()
        .position(|&unit| unit == 0)
        .filter(|&end| end != 0)
        .ok_or("文件对话框没有返回有效路径")?;
    Ok(Some(PathBuf::from(OsString::from_wide(&file[..end]))))
}
