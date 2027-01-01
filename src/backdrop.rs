use anyhow::Result;
#[cfg(any(windows, target_os = "linux"))]
use anyhow::Context;
use cpui::Ui;
#[cfg(any(windows, target_os = "linux"))]
use cpui::raw_window_handle::{HasWindowHandle, RawWindowHandle};
#[cfg(target_os = "linux")]
use wayland_backend::client::{Backend, ObjectId};
#[cfg(target_os = "linux")]
use wayland_client::globals::{BindError, GlobalListContents, registry_queue_init};
#[cfg(target_os = "linux")]
use wayland_client::protocol::{wl_registry::WlRegistry, wl_surface::WlSurface};
#[cfg(target_os = "linux")]
use wayland_client::{Connection, EventQueue, Proxy, QueueHandle};
#[cfg(target_os = "linux")]
use wayland_protocols_plasma::blur::client::org_kde_kwin_blur::OrgKdeKwinBlur;
#[cfg(target_os = "linux")]
use wayland_protocols_plasma::blur::client::org_kde_kwin_blur_manager::OrgKdeKwinBlurManager;

#[derive(Default)]
pub struct NativeBackdrop {
    enabled: Option<bool>,
    #[cfg(target_os = "linux")]
    backend: Option<LinuxBackend>,
    #[cfg(target_os = "linux")]
    wayland_blur: Option<WaylandBlur>,
}

impl NativeBackdrop {
    pub fn update(&mut self, ui: &Ui<'_>, enabled: bool) -> Result<Option<bool>> {
        if self.enabled == Some(enabled) {
            return Ok(None);
        }

        let result = if enabled {
            self.enable(ui)
        } else {
            self.disable(ui)
        };
        self.enabled = Some(enabled);
        match result {
            Ok(supported) => Ok(Some(supported)),
            Err(error) => Err(error),
        }
    }

    fn enable(&mut self, ui: &Ui<'_>) -> Result<bool> {
        #[cfg(windows)]
        {
            enable_windows(ui)
        }

        #[cfg(target_os = "linux")]
        {
            self.enable_linux(ui)
        }

        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = ui;
            Ok(false)
        }
    }

    fn disable(&mut self, ui: &Ui<'_>) -> Result<bool> {
        if self.enabled != Some(true) {
            return Ok(true);
        }

        #[cfg(windows)]
        {
            disable_windows(ui)
        }

        #[cfg(target_os = "linux")]
        {
            match self.backend.take() {
                Some(LinuxBackend::X11) => {
                    let window = ui
                        .window_handle()
                        .context("getting the native window handle to disable blur")?;
                    let RawWindowHandle::Xlib(window) = window.as_raw() else {
                        return Ok(false);
                    };
                    set_x11_blur(window.window as u32, false)?;
                    Ok(true)
                }
                Some(LinuxBackend::Wayland) => {
                    let blur = self
                        .wayland_blur
                        .take()
                        .context("missing the active Wayland blur handle")?;
                    blur.unset()?;
                    Ok(true)
                }
                None => Ok(true),
            }
        }

        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = ui;
            Ok(false)
        }
    }

    #[cfg(target_os = "linux")]
    fn enable_linux(&mut self, ui: &Ui<'_>) -> Result<bool> {
        use cpui::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};

        let window = ui
            .window_handle()
            .context("getting the native window handle for blur")?;
        match window.as_raw() {
            RawWindowHandle::Xlib(window) => {
                set_x11_blur(window.window as u32, true)?;
                self.backend = Some(LinuxBackend::X11);
                Ok(true)
            }
            RawWindowHandle::Wayland(surface) => {
                let display = ui
                    .display_handle()
                    .context("getting the Wayland display handle for blur")?;
                let RawDisplayHandle::Wayland(display) = display.as_raw() else {
                    return Ok(false);
                };
                let Some(blur) = WaylandBlur::create(
                    display.display.as_ptr().cast(),
                    surface.surface.as_ptr().cast(),
                )?
                else {
                    return Ok(false);
                };
                self.wayland_blur = Some(blur);
                self.backend = Some(LinuxBackend::Wayland);
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

#[cfg(windows)]
#[derive(Clone, Copy)]
pub struct WindowBoundsDiagnostics {
    pub cpui_maximized: bool,
    pub native_maximized: bool,
    pub current: (i32, i32, i32, i32),
    pub work_area: (i32, i32, i32, i32),
    pub client_origin: (i32, i32),
    pub client_size: (i32, i32),
    pub usable_client_width: Option<i32>,
}

pub fn maximized_content_insets(
    maximized: bool,
    client_origin: (i32, i32),
    client_size: (i32, i32),
    work_area: (i32, i32, i32, i32),
    scale: f32,
) -> cpui::Edges {
    if !maximized {
        return cpui::Edges::default();
    }

    let client_right = client_origin.0.saturating_add(client_size.0);
    let client_bottom = client_origin.1.saturating_add(client_size.1);
    cpui::Edges {
        left: work_area.0.saturating_sub(client_origin.0).max(0) as f32 / scale,
        top: work_area.1.saturating_sub(client_origin.1).max(0) as f32 / scale,
        right: client_right.saturating_sub(work_area.2).max(0) as f32 / scale,
        bottom: client_bottom.saturating_sub(work_area.3).max(0) as f32 / scale,
    }
}

#[cfg(windows)]
pub fn window_bounds_diagnostics(ui: &Ui<'_>) -> Result<WindowBoundsDiagnostics> {
    use windows_sys::Win32::Graphics::Gdi::{
        ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClientRect, GetWindowRect, IsZoomed,
    };

    let window = ui
        .window_handle()
        .context("getting the native window handle to inspect its bounds")?;
    let RawWindowHandle::Win32(window) = window.as_raw() else {
        return Ok(WindowBoundsDiagnostics {
            cpui_maximized: ui.window_maximized(),
            native_maximized: false,
            current: (0, 0, 0, 0),
            work_area: (0, 0, 0, 0),
            client_origin: (0, 0),
            client_size: (0, 0),
            usable_client_width: None,
        });
    };
    let hwnd = window.hwnd.get() as _;

    // SAFETY: the handle belongs to the live CPUI window.
    let native_maximized = unsafe { IsZoomed(hwnd) } != 0;
    let cpui_maximized = ui.window_maximized();

    let mut current = windows_sys::Win32::Foundation::RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: `hwnd` is live and `current` is a valid output pointer.
    if unsafe { GetWindowRect(hwnd, &mut current) } == 0 {
        anyhow::bail!("getting the window bounds failed");
    }

    let mut client = windows_sys::Win32::Foundation::RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: `hwnd` is live and `client` is a valid output pointer.
    if unsafe { GetClientRect(hwnd, &mut client) } == 0 {
        anyhow::bail!("getting the window client bounds failed");
    }
    let mut client_origin = windows_sys::Win32::Foundation::POINT {
        x: client.left,
        y: client.top,
    };
    // SAFETY: `hwnd` is live and `client_origin` is a valid in/out point.
    if unsafe { ClientToScreen(hwnd, &mut client_origin) } == 0 {
        anyhow::bail!("converting the client origin to screen coordinates failed");
    }

    // SAFETY: `hwnd` is live; nearest monitor is valid for the current window.
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    // SAFETY: MONITORINFO is a plain C struct, and all-zero fields are valid until populated.
    let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = size_of::<MONITORINFO>() as u32;
    // SAFETY: `monitor` is valid and `info` has its size initialized.
    if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
        anyhow::bail!("getting the maximized window's monitor work area failed");
    }

    let work_area = info.rcWork;
    let current_bounds = (current.left, current.top, current.right, current.bottom);
    let work_bounds = (
        work_area.left,
        work_area.top,
        work_area.right,
        work_area.bottom,
    );
    let client_width = client.right - client.left;
    let usable_client_width = if cpui_maximized || native_maximized {
        let visible_right = client_origin
            .x
            .saturating_add(client_width)
            .min(work_area.right);
        Some(visible_right.saturating_sub(client_origin.x).max(0))
    } else {
        None
    };

    Ok(WindowBoundsDiagnostics {
        cpui_maximized,
        native_maximized,
        current: current_bounds,
        work_area: work_bounds,
        client_origin: (client_origin.x, client_origin.y),
        client_size: (client_width, client.bottom - client.top),
        usable_client_width,
    })
}

#[cfg(test)]
mod tests {
    use super::maximized_content_insets;

    #[test]
    fn maximized_content_insets_remove_client_overflow_on_each_edge() {
        assert_eq!(
            maximized_content_insets(
                true,
                (-8, -8),
                (1936, 1038),
                (0, 0, 1920, 1022),
                1.0,
            ),
            cpui::Edges {
                left: 8.0,
                top: 8.0,
                right: 8.0,
                bottom: 8.0,
            }
        );
    }

    #[test]
    fn restored_window_has_no_content_insets() {
        assert_eq!(
            maximized_content_insets(false, (0, 0), (800, 600), (0, 0, 1920, 1022), 1.0),
            cpui::Edges::default()
        );
    }

    #[test]
    fn maximized_content_insets_convert_physical_overflow_to_logical_pixels() {
        assert_eq!(
            maximized_content_insets(
                true,
                (-16, -16),
                (3872, 2076),
                (0, 0, 3840, 2044),
                2.0,
            ),
            cpui::Edges {
                left: 8.0,
                top: 8.0,
                right: 8.0,
                bottom: 8.0,
            }
        );
    }
}

#[cfg(windows)]
fn enable_windows(ui: &Ui<'_>) -> Result<bool> {
    set_windows_blur(ui, true)
}

#[cfg(windows)]
fn disable_windows(ui: &Ui<'_>) -> Result<bool> {
    set_windows_blur(ui, false)
}

#[cfg(windows)]
fn set_windows_blur(ui: &Ui<'_>, enabled: bool) -> Result<bool> {
    use windows_sys::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_SYSTEMBACKDROP_TYPE, DWMSBT_NONE, DWMSBT_TRANSIENTWINDOW,
    };

    let window = ui
        .window_handle()
        .context("getting the native window handle for blur")?;
    let RawWindowHandle::Win32(window) = window.as_raw() else {
        return Ok(false);
    };
    let backdrop_type = if enabled {
        DWMSBT_TRANSIENTWINDOW
    } else {
        DWMSBT_NONE
    };
    // SAFETY: the HWND comes from the live CPUI window, and the attribute points to a valid
    // backdrop-type value for the duration of the call.
    let result = unsafe {
        DwmSetWindowAttribute(
            window.hwnd.get() as _,
            DWMWA_SYSTEMBACKDROP_TYPE as u32,
            std::ptr::addr_of!(backdrop_type).cast::<std::ffi::c_void>(),
            std::mem::size_of_val(&backdrop_type) as u32,
        )
    };
    if result < 0 {
        anyhow::bail!(
            "Windows DWM rejected the backdrop type (HRESULT 0x{:08X})",
            result as u32
        );
    }
    Ok(true)
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
enum LinuxBackend {
    X11,
    Wayland,
}

#[cfg(target_os = "linux")]
fn set_x11_blur(window: u32, enabled: bool) -> Result<()> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, PropMode};
    use x11rb::wrapper::ConnectionExt as _;

    let (connection, _) = x11rb::connect(None).context("connecting to the X11 server for blur")?;
    let atom = connection
        .intern_atom(false, b"_KDE_NET_WM_BLUR_BEHIND_REGION")
        .context("requesting the KDE blur property")?
        .reply()
        .context("reading the KDE blur property atom")?
        .atom;
    if enabled {
        connection
            .change_property32(
                PropMode::REPLACE,
                window,
                atom,
                AtomEnum::CARDINAL,
                &[],
            )
            .context("setting the KDE blur region")?
            .check()
            .context("setting the KDE blur region")?;
    } else {
        connection
            .delete_property(window, atom)
            .context("clearing the KDE blur region")?
            .check()
            .context("clearing the KDE blur region")?;
    }
    connection.flush().context("flushing the X11 blur request")?;
    Ok(())
}

#[cfg(target_os = "linux")]
struct WaylandBlur {
    connection: Connection,
    manager: OrgKdeKwinBlurManager,
    surface: WlSurface,
    blur: OrgKdeKwinBlur,
    _queue: EventQueue<BlurDispatch>,
}

#[cfg(target_os = "linux")]
impl WaylandBlur {
    fn create(
        display: *mut std::ffi::c_void,
        surface: *mut std::ffi::c_void,
    ) -> Result<Option<Self>> {
        // SAFETY: both pointers come from the live CPUI Wayland window. The backend borrows
        // Winit's display and is kept only while the window is active.
        let backend = unsafe { Backend::from_foreign_display(display.cast()) };
        let connection = Connection::from_backend(backend);
        // SAFETY: this is the live window's wl_surface, used only for blur requests.
        let surface_id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.cast()) }
            .context("creating a Wayland surface handle for blur")?;
        let surface = WlSurface::from_id(&connection, surface_id)
            .context("binding a Wayland surface handle for blur")?;
        let (globals, queue) = registry_queue_init::<BlurDispatch>(&connection)
            .context("reading Wayland compositor globals for blur")?;
        let queue_handle = queue.handle();
        let manager: OrgKdeKwinBlurManager = match globals.bind(&queue_handle, 1..=1, ()) {
            Ok(manager) => manager,
            Err(BindError::NotPresent) => return Ok(None),
            Err(error) => return Err(error).context("binding the KDE Wayland blur manager"),
        };
        let blur = manager.create(&surface, &queue_handle, ());
        blur.commit();
        connection
            .flush()
            .context("sending the Wayland blur request")?;

        Ok(Some(Self {
            connection,
            manager,
            surface,
            blur,
            _queue: queue,
        }))
    }

    fn unset(self) -> Result<()> {
        self.manager.unset(&self.surface);
        self.blur.release();
        self.connection
            .flush()
            .context("sending the Wayland blur removal request")
    }
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct BlurDispatch;

#[cfg(target_os = "linux")]
impl wayland_client::Dispatch<
    WlRegistry,
    GlobalListContents,
> for BlurDispatch
{
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(target_os = "linux")]
impl wayland_client::Dispatch<
    OrgKdeKwinBlurManager,
    (),
> for BlurDispatch
{
    fn event(
        _: &mut Self,
        _: &OrgKdeKwinBlurManager,
        _: <OrgKdeKwinBlurManager as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(target_os = "linux")]
impl wayland_client::Dispatch<
    OrgKdeKwinBlur,
    (),
> for BlurDispatch
{
    fn event(
        _: &mut Self,
        _: &OrgKdeKwinBlur,
        _: <OrgKdeKwinBlur as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

