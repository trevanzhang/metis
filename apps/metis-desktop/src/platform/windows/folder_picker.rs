//! Native folder picker for choosing a session workspace root.
//!
//! The dialog runs on a dedicated STA thread and is invoked from a
//! background worker, so opening it never blocks the GPUI main thread.

use std::path::PathBuf;

/// Show the native folder picker owned by `owner_hwnd` (raw HWND or 0).
///
/// Returns `Ok(Some(path))` when a folder was chosen, `Ok(None)` when the user
/// cancelled, and `Err(message)` for platform failures.
pub fn pick_folder(owner_hwnd: isize) -> Result<Option<PathBuf>, String> {
    Ok(pick_paths(owner_hwnd, true)?.and_then(|mut paths| paths.pop()))
}

pub fn pick_paths(owner_hwnd: isize, folders: bool) -> Result<Option<Vec<PathBuf>>, String> {
    #[cfg(windows)]
    {
        let handle = std::thread::Builder::new()
            .name("metis-folder-picker".to_string())
            .spawn(move || pick_sta(owner_hwnd, folders))
            .map_err(|error| format!("启动文件选择线程失败：{error}"))?;
        handle
            .join()
            .map_err(|_| "文件选择对话框线程异常退出".to_string())?
    }
    #[cfg(not(windows))]
    {
        let _ = (owner_hwnd, folders);
        Err("当前平台不支持系统文件选择对话框".to_string())
    }
}

#[cfg(windows)]
fn pick_sta(owner_hwnd: isize, folders: bool) -> Result<Option<Vec<PathBuf>>, String> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::UI::Shell::{
        FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS,
        FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
    };
    use windows::core::HRESULT;

    const ERROR_CANCELLED_HRESULT: HRESULT = HRESULT(0x8007_04C7_u32 as i32);

    let init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    if init.is_err() {
        return Err(format!("初始化文件选择对话框失败：{init:?}"));
    }
    let outcome = (|| -> Result<Option<Vec<PathBuf>>, String> {
        unsafe {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
                    .map_err(|error| format!("创建文件选择对话框失败：{error}"))?;
            let options = dialog
                .GetOptions()
                .map_err(|error| format!("读取文件选择选项失败：{error}"))?;
            dialog
                .SetOptions(
                    options
                        | FOS_FORCEFILESYSTEM
                        | if folders {
                            FOS_PICKFOLDERS
                        } else {
                            FOS_ALLOWMULTISELECT | FOS_FILEMUSTEXIST
                        },
                )
                .map_err(|error| format!("设置文件选择选项失败：{error}"))?;
            let owner = if owner_hwnd == 0 {
                None
            } else {
                Some(HWND(owner_hwnd as *mut core::ffi::c_void))
            };
            match dialog.Show(owner) {
                Ok(()) => {
                    let results = dialog.GetResults().map_err(|e| e.to_string())?;
                    let mut paths = Vec::new();
                    for index in 0..results.GetCount().map_err(|e| e.to_string())? {
                        let item = results.GetItemAt(index).map_err(|e| e.to_string())?;
                        let raw = item
                            .GetDisplayName(SIGDN_FILESYSPATH)
                            .map_err(|e| e.to_string())?;
                        let converted = raw.to_string();
                        CoTaskMemFree(Some(raw.0 as *const core::ffi::c_void));
                        paths.push(PathBuf::from(converted.map_err(|e| e.to_string())?));
                    }
                    Ok(Some(paths))
                }
                Err(error) if error.code() == ERROR_CANCELLED_HRESULT => Ok(None),
                Err(error) => Err(format!("打开文件选择对话框失败：{error}")),
            }
        }
    })();
    unsafe {
        CoUninitialize();
    }
    outcome
}
