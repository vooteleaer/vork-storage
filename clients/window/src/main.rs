#![cfg_attr(windows, windows_subsystem = "windows")]
//! vØrk storage's own window (vØrk ADR-0033): the page vork-web serves, in
//! the system's web view (WebView2 on Windows, WebKitGTK on Linux), with a
//! tray icon. Nothing listens on a port: the page's requests go to a custom
//! scheme answered here, by the same calls vork-web makes (`vork_web::answer`),
//! which talk to the user's vorkd.
//!
//!     vork-storage-window [--hidden]    (--hidden: start in the tray, for login)
//!
//! One per user: a second start shows the first one's window.

use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Icon, WindowBuilder};
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use wry::http::Response;
use wry::{NewWindowResponse, WebContext, WebViewBuilder};

/// Where the page lives: WebView2 maps custom schemes to http://<scheme>.localhost.
#[cfg(windows)]
const HOME: &str = "http://vorkstorage.localhost/";
#[cfg(not(windows))]
const HOME: &str = "vorkstorage://localhost/";

/// Tells the page it's in the window (it then sends a POST's body in the address too).
const INIT: &str = "window.VORK_WINDOW = true;";

const USAGE: &str = "usage: vork-storage-window [--hidden]\n  --hidden  start in the tray (for starting with the session)";

enum UserEvent {
    Menu(MenuEvent),
    Tray(TrayIconEvent),
    /// Another start asked for the window.
    Show,
}

fn main() {
    let mut hidden = false;
    for a in std::env::args().skip(1) {
        match a.as_str() {
            "--hidden" => hidden = true,
            _ => {
                eprintln!("{USAGE}");
                std::process::exit(2);
            }
        }
    }
    run(hidden);
}

/// The command a page put in the address (`?c=…`, percent-encoded): WebKitGTK
/// gives a custom scheme's requests no body, so the page sends it there too.
fn command_in(query: Option<&str>) -> Option<Vec<u8>> {
    let v = query?.split('&').find_map(|p| p.strip_prefix("c="))?;
    let (b, mut out, mut i) = (v.as_bytes(), Vec::new(), 0);
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                out.push(u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).ok()?, 16).ok()?);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    Some(out)
}

fn run(hidden: bool) {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    // One per user: a second start shows this one's window and ends (one
    // started at login, `--hidden`, just ends).
    if !single::claim(hidden, move || {
        let _ = proxy.send_event(UserEvent::Show);
    }) {
        return;
    }
    let proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(move |e| {
        let _ = proxy.send_event(UserEvent::Menu(e));
    }));
    let proxy = event_loop.create_proxy();
    TrayIconEvent::set_event_handler(Some(move |e| {
        let _ = proxy.send_event(UserEvent::Tray(e));
    }));

    let (rgba, size) = icon_rgba(64);
    let window = WindowBuilder::new()
        .with_title("vØrk storage")
        .with_inner_size(LogicalSize::new(1100.0, 760.0))
        .with_min_inner_size(LogicalSize::new(520.0, 400.0))
        .with_window_icon(Icon::from_rgba(rgba.clone(), size, size).ok())
        .with_visible(!hidden)
        .build(&event_loop)
        .expect("a window");

    // The web view keeps its data per user, not next to the program.
    let mut context = WebContext::new(Some(data_dir()));
    let builder = WebViewBuilder::new_with_web_context(&mut context)
        .with_initialization_script(INIT)
        .with_asynchronous_custom_protocol("vorkstorage".into(), |_id, request, responder| {
            // vorkd may take a moment (some calls take seconds): never on the UI thread.
            std::thread::spawn(move || {
                let uri = request.uri();
                let path = match uri.query() {
                    Some(q) => format!("{}?{q}", uri.path()),
                    None => uri.path().to_string(),
                };
                let body = if request.method() == "POST" {
                    Some(if request.body().is_empty() { command_in(uri.query()).unwrap_or_default() } else { request.body().clone() })
                } else {
                    None
                };
                let (status, kind, out) = vork_web::answer(&path, body.as_deref());
                let response = Response::builder()
                    .status(status)
                    .header("Content-Type", kind)
                    .header("Cache-Control", "no-store")
                    .body(out)
                    .unwrap_or_else(|_| Response::new(Vec::new()));
                responder.respond(response);
            });
        })
        .with_navigation_handler(|url| url.starts_with(HOME))
        // A web link opens in the browser.
        .with_new_window_req_handler(|url, _| {
            if url.starts_with("https://") {
                open_browser(&url);
            }
            NewWindowResponse::Deny
        })
        .with_url(HOME);
    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(&window);
    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        builder.build_gtk(window.default_vbox().expect("a GTK box"))
    };
    let webview = match webview {
        Ok(w) => w,
        Err(e) => {
            eprintln!("vork-storage-window: no web view ({e})");
            std::process::exit(1);
        }
    };

    let open = MenuItem::new("Open vØrk storage", true, None);
    let quit = MenuItem::new("Quit", true, None);
    let mut tray = None;

    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        let _ = &webview;
        match event {
            // The tray icon is made once the loop runs (GTK must be up on Linux).
            Event::NewEvents(StartCause::Init) => {
                let menu = Menu::new();
                let _ = menu.append_items(&[&open, &quit]);
                tray = TrayIconBuilder::new()
                    .with_menu(Box::new(menu))
                    .with_menu_on_left_click(false)
                    .with_tooltip("vØrk storage")
                    .with_icon(tray_icon::Icon::from_rgba(rgba.clone(), size, size).expect("an icon"))
                    .build()
                    .map_err(|e| eprintln!("vork-storage-window: no tray icon ({e})"))
                    .ok();
            }
            // The page fills the window at every size (maximized too).
            #[cfg(not(target_os = "linux"))]
            Event::WindowEvent { event: WindowEvent::Resized(size), .. } => {
                let _ = webview.set_bounds(wry::Rect {
                    position: wry::dpi::PhysicalPosition::new(0, 0).into(),
                    size: wry::dpi::PhysicalSize::new(size.width, size.height).into(),
                });
            }
            // Closing the window keeps the app in the tray; Quit ends it.
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                if tray.is_some() {
                    window.set_visible(false);
                } else {
                    *flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(UserEvent::Menu(e)) if e.id == quit.id() => {
                tray.take();
                *flow = ControlFlow::Exit;
            }
            Event::UserEvent(UserEvent::Menu(e)) if e.id == open.id() => show(&window),
            Event::UserEvent(UserEvent::Show) => show(&window),
            Event::UserEvent(UserEvent::Tray(TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. })) => show(&window),
            _ => {}
        }
    });
}

/// One window per user.
mod single {
    /// Whether this is the first: then `show` is called whenever another
    /// start asks for the window. A later one asks (unless it starts hidden)
    /// and gets false.
    #[cfg(windows)]
    pub fn claim(hidden: bool, show: impl Fn() + Send + 'static) -> bool {
        use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
        use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};
        let name: Vec<u16> = "Local\\vork-storage-window-show\0".encode_utf16().collect();
        // Safe: the name is NUL-terminated; the handle lives as long as the process.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) };
        if event.is_null() {
            return true;
        }
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            if !hidden {
                unsafe { SetEvent(event) };
            }
            return false;
        }
        let event = event as usize;
        std::thread::spawn(move || {
            loop {
                unsafe { WaitForSingleObject(event as _, INFINITE) };
                show();
            }
        });
        true
    }

    #[cfg(unix)]
    pub fn claim(hidden: bool, show: impl Fn() + Send + 'static) -> bool {
        use std::io::{Read, Write};
        use std::os::unix::net::{UnixListener, UnixStream};
        let dir = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let path = dir.join(format!("vork-storage-window-{}.sock", unsafe { getuid() }));
        if let Ok(mut other) = UnixStream::connect(&path) {
            // A byte is the request; one started hidden doesn't make it.
            if !hidden {
                let _ = other.write_all(b"s");
            }
            return false;
        }
        let _ = std::fs::remove_file(&path);
        let Ok(listener) = UnixListener::bind(&path) else { return true };
        std::thread::spawn(move || {
            for mut conn in listener.incoming().flatten() {
                let mut b = [0u8; 1];
                if conn.read(&mut b).is_ok_and(|n| n == 1) {
                    show();
                }
            }
        });
        true
    }

    #[cfg(unix)]
    unsafe extern "C" {
        fn getuid() -> u32;
    }
}

fn show(window: &tao::window::Window) {
    window.set_visible(true);
    window.set_minimized(false);
    window.set_focus();
}

fn data_dir() -> std::path::PathBuf {
    use std::path::PathBuf;
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share"));
    base.join("vork-storage").join("window")
}

fn open_browser(url: &str) {
    #[cfg(windows)]
    let r = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn();
    #[cfg(not(windows))]
    let r = std::process::Command::new("xdg-open").arg(url).spawn();
    if let Err(e) = r {
        eprintln!("vork-storage-window: couldn't open a browser ({e})");
    }
}

/// The icon (vork-web's icon.svg), drawn and antialiased: a white cylinder
/// (a store) on a teal-to-blue rounded square.
fn icon_rgba(n: u32) -> (Vec<u8>, u32) {
    let s = n as f32 / 64.0;
    let (c, radius) = (32.0 * s, 18.0 * s);
    let half = 1.8 * s;
    let cover = |d: f32| (0.5 - d).clamp(0.0, 1.0);
    // Distance to an ellipse's outline, to first order; `lower` keeps its lower half only.
    let ellipse = |p: (f32, f32), cx: f32, cy: f32, rx: f32, ry: f32, lower: bool| {
        let (dx, dy) = (p.0 - cx * s, p.1 - cy * s);
        let (rx, ry) = (rx * s, ry * s);
        if lower && dy < 0.0 {
            // The half's ends: the points (cx ± rx, cy).
            return ((dx.abs() - rx).powi(2) + dy * dy).sqrt();
        }
        let f = (dx / rx).powi(2) + (dy / ry).powi(2) - 1.0;
        let g = ((2.0 * dx / (rx * rx)).powi(2) + (2.0 * dy / (ry * ry)).powi(2)).sqrt().max(1e-3);
        f.abs() / g
    };
    let mut px = Vec::with_capacity((n * n * 4) as usize);
    for y in 0..n {
        for x in 0..n {
            let p = (x as f32 + 0.5, y as f32 + 0.5);
            let (qx, qy) = ((p.0 - c).abs() - (c - radius), (p.1 - c).abs() - (c - radius));
            let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - radius;
            let square = cover(outside);
            let side = |sx: f32| {
                let (dx, y0, y1) = (p.0 - sx * s, 19.0 * s, 45.0 * s);
                let dy = if p.1 < y0 { y0 - p.1 } else if p.1 > y1 { p.1 - y1 } else { 0.0 };
                (dx * dx + dy * dy).sqrt()
            };
            let d = ellipse(p, 32.0, 19.0, 14.0, 5.5, false)
                .min(ellipse(p, 32.0, 45.0, 14.0, 5.5, true))
                .min(ellipse(p, 32.0, 32.0, 14.0, 5.5, true))
                .min(side(18.0))
                .min(side(46.0));
            let white = cover(d - half);
            // #22c3a6 to #4f8dff along the diagonal.
            let g = ((p.0 + p.1) / (2.0 * n as f32)).clamp(0.0, 1.0);
            let base = [34.0 + (79.0 - 34.0) * g, 195.0 + (141.0 - 195.0) * g, 166.0 + (255.0 - 166.0) * g];
            for ch in base {
                px.push((ch + (255.0 - ch) * white).round() as u8);
            }
            px.push((square * 255.0).round() as u8);
        }
    }
    (px, n)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_command_comes_from_the_address() {
        let c = super::command_in(Some("c=%7B%22ns%22%3A%22my%20music%22%7D")).unwrap();
        assert_eq!(c, br#"{"ns":"my music"}"#);
        assert_eq!(super::command_in(Some("x=1")), None);
    }

    #[test]
    fn the_icon_is_square() {
        let (px, n) = super::icon_rgba(32);
        assert_eq!(px.len(), (n * n * 4) as usize);
    }
}
