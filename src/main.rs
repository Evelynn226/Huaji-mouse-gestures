#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(any(windows, test))]
mod config;
#[cfg(windows)]
mod file_dialog;
#[cfg(any(windows, test))]
mod gesture;
#[cfg(windows)]
mod platform;
#[cfg(any(windows, test))]
mod shortcut;
#[cfg(windows)]
mod startup;
#[cfg(windows)]
mod ui;

#[cfg(windows)]
fn main() {
    if let Err(err) = run() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        let wide = |s: &str| {
            s.encode_utf16()
                .chain(std::iter::once(0))
                .collect::<Vec<u16>>()
        };
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                wide(&err).as_ptr(),
                wide("划迹 · 无法启动").as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

#[cfg(windows)]
fn run() -> Result<(), String> {
    use eframe::egui;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let startup_launch = std::env::args_os().skip(1).any(|arg| arg == startup::ARG);
    let Some(_instance) = platform::SingleInstance::acquire(!startup_launch)
        .map_err(|e| format!("无法检查是否已有划迹在运行：{e}"))?
    else {
        return Ok(());
    };
    let (config, load_error) = match config::Config::load() {
        Ok(options) => (options, None),
        Err(error) => (
            config::Config {
                enabled: false,
                ..Default::default()
            },
            Some(format!("{error}。手势已暂停，本次启动使用默认设置。")),
        ),
    };
    let (runtime, control, tray, start_error) = match platform::Runtime::start(config.clone()) {
        Ok((runtime, control, tray)) => (Some(runtime), Some(control), tray, None),
        Err(error) => (None, None, false, Some(error)),
    };
    let tray_error =
        (runtime.is_some() && !tray).then(|| "托盘图标不可用；关闭设置窗口将退出划迹。".to_owned());
    let messages: Vec<_> = [load_error, start_error, tray_error]
        .into_iter()
        .flatten()
        .collect();
    let runtime_error = (!messages.is_empty()).then(|| messages.join("\n"));

    // eframe 0.31.1's Glow backend forcibly shows the root after its first paint.
    // Do not create any settings window until the tray or a manual launch asks for it.
    if startup_launch
        && tray
        && runtime_error.is_none()
        && !runtime.as_ref().is_some_and(|rt| rt.wait_for_settings())
    {
        return Ok(());
    }

    let icon = egui::IconData {
        rgba: include_bytes!("../resources/huaji.rgba").to_vec(),
        width: 64,
        height: 64,
    };
    let native = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1024.0, 720.0])
            .with_min_inner_size([760.0, 530.0])
            .with_icon(icon),
        centered: true,
        ..Default::default()
    };
    let result = eframe::run_native(
        "划迹 · 鼠标手势",
        native,
        Box::new(move |cc| {
            if let Some(ctl) = &control {
                if let Ok(handle) = cc.window_handle() {
                    if let RawWindowHandle::Win32(win) = handle.as_raw() {
                        ctl.attach(win.hwnd.get() as _, cc.egui_ctx.clone());
                    }
                }
            }
            Ok(Box::new(Shell {
                inner: ui::app(cc, config, control, runtime_error),
                tray,
            }))
        }),
    );
    drop(runtime);
    result.map_err(|e| e.to_string())
}

#[cfg(windows)]
struct Shell {
    inner: Box<dyn eframe::App>,
    tray: bool,
}
#[cfg(windows)]
impl eframe::App for Shell {
    fn update(&mut self, ctx: &eframe::egui::Context, frame: &mut eframe::Frame) {
        use eframe::egui::{ViewportCommand, ViewportId};
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        if platform::exit_requested() {
            // The tray may have requested exit before the GUI HWND was attached.
            if !close_requested {
                ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Close);
            }
        } else if self.tray && close_requested {
            ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::CancelClose);
            ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Visible(false));
        }
        self.inner.update(ctx, frame);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("划迹仅支持 Windows 10 / 11。");
}
