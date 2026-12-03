// The MCP `tool_list()` builds one large nested `serde_json::json!` literal;
// with ~40 tools it exceeds the default macro recursion limit (128).
#![recursion_limit = "512"]

mod core;
mod i18n;
mod model;
mod ui;

use std::time::Duration;

use relm4::gtk::gio::prelude::{ApplicationExt, ApplicationExtManual};
use relm4::gtk::{gio, glib};
use relm4::{RelmApp, adw};

const APP_ID: &str = "de.cais.Emilia";

/// Inside the Flatpak, a device without a DRM render node has no GPU the
/// runtime's Mesa can drive — e.g. libhybris phones, whose Android GPU driver
/// only the host can load. GTK would then pick Vulkan on lavapipe, which loads
/// LLVM and compiles shaders on every start; the Cairo renderer starts about
/// 1 s sooner there (measured on a MediaTek/Mali phone: 3.4 s → 2.2 s cold,
/// 2.35 s → 1.45 s warm to the first frame). Outside the Flatpak the host may
/// render through libhybris without a render node, so nothing changes there,
/// and an explicit `GSK_RENDERER` always wins.
fn software_only_renderer() -> bool {
    if std::env::var_os("GSK_RENDERER").is_some()
        || !std::path::Path::new("/.flatpak-info").exists()
    {
        return false;
    }
    let has_render_node = std::fs::read_dir("/dev/dri").is_ok_and(|dir| {
        dir.flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("renderD"))
    });
    !has_render_node
}

/// GStreamer's `souphttpsrc` streams podcast episodes and remote files through
/// libsoup, which speaks HTTP/2 to CDNs that offer it. There libsoup takes one
/// 6 MiB flow-control window of an episode in a burst and grants more only once
/// playback has used it up. Several CDNs (Megaphone/Akamai, measured on a phone
/// with GStreamer 1.28.6) drop the connection while it waits, and libsoup
/// leaves the read blocked without an error: after about five minutes the audio
/// stops until the player's stall watchdog reconnects ten seconds later. Over
/// HTTP/1.1, TCP flow control paces the download at playback speed and the
/// connection never sits idle. An explicit `SOUP_FORCE_HTTP1` always wins.
fn wants_soup_http1(current: Option<std::ffi::OsString>) -> bool {
    current.is_none()
}

/// Keeps Emilia's own thread-locals off the TLS slots of Android's bionic.
///
/// On aarch64 glibc puts the executable's static TLS block right after the
/// 16-byte TCB, at tp+16. On libhybris phones the Android GPU driver (Mali's
/// libGLES) writes bionic's slots tp+16..tp+63 (`TLS_SLOT_APP` ..
/// `TLS_SLOT_ART_THREAD_SELF`, e.g. the current GL API in `TLS_SLOT_OPENGL_API`)
/// with inline code. The distribution's preloaded `libhybris-tls-padding.so`
/// only covers them for executables without TLS of their own. Emilia's block
/// sat there, and the GL driver nulled the cover decoder's `Rc` in it: a
/// SIGSEGV on the first thumbnail decode after rendering (radio search,
/// 0.8.65 on the native package). An alignment of 64 makes both the linker and
/// glibc start the block at tp+64, past bionic's last slot, as Android's own
/// linker demands of arm64 executables.
#[cfg(all(target_arch = "aarch64", target_os = "linux"))]
#[repr(align(64))]
struct BionicTlsGap(#[allow(dead_code)] u8);

#[cfg(all(target_arch = "aarch64", target_os = "linux"))]
thread_local! {
    static BIONIC_TLS_GAP: BionicTlsGap = const { BionicTlsGap(0) };
}

fn main() {
    // Referenced so the link keeps the variable (and with it the alignment).
    #[cfg(all(target_arch = "aarch64", target_os = "linux"))]
    BIONIC_TLS_GAP.with(|gap| {
        std::hint::black_box(std::ptr::from_ref(gap));
    });
    // aws-lc-rs (post-quantum key exchange) for any rustls config a
    // dependency builds with the process default; Emilia's own name it.
    core::tls::install_default();
    // Before any thread exists, like the renderer choice below.
    if wants_soup_http1(std::env::var_os("SOUP_FORCE_HTTP1")) {
        // SAFETY: no other thread exists yet (first statement of `main`).
        unsafe { std::env::set_var("SOUP_FORCE_HTTP1", "1") };
    }
    // Decided before anything else runs: setting the variable is only sound
    // while the process is still single-threaded, and GTK reads it on startup.
    let cairo_fallback = software_only_renderer();
    if cairo_fallback {
        // SAFETY: no other thread exists yet (start of `main`).
        unsafe { std::env::set_var("GSK_RENDERER", "cairo") };
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "emilia=info".into()),
        )
        .init();
    if cairo_fallback {
        tracing::info!("no GPU render node in the sandbox, using the Cairo renderer");
    }

    // Route panics through tracing as well. The default hook only writes to
    // stderr, which is nowhere to be seen when the app was started from a
    // desktop launcher or inside the Flatpak sandbox — so a panic on the UI
    // thread would take the window down leaving no trace in the log. Chained
    // after the default hook, so the usual stderr output (and backtrace, when
    // `RUST_BACKTRACE` is set) is kept.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let where_ = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "unknown location".to_string());
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("unnamed").to_string();
        tracing::error!("panic in thread '{thread}' at {where_}: {}", info);
        default_hook(info);
    }));

    // Initialize i18n before any UI construction. The saved language takes
    // precedence; an explicit "system" follows the locale. With no entry at all
    // (first run) we also follow the system locale, so the first-run setup
    // appears in the user's language – if its catalog is missing, gettext falls
    // back to the English source strings anyway.
    let saved = core::db::Library::open()
        .ok()
        .and_then(|lib| lib.get_setting("ui_language").ok().flatten());
    let lang: Option<&str> = match saved.as_deref() {
        None => None,             // first run → follow the system locale
        Some("system") => None,   // explicitly follow the system locale
        Some(code) => Some(code), // a chosen language (any of the supported ones)
    };
    i18n::init(lang);

    // HANDLES_OPEN: files on the command line (`%U` in the desktop entry) arrive
    // through the `open` signal, see `App::init`.
    let gtk_app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();

    // A later start only hands over to the running instance and has to end then.
    // `RelmApp::run` closes with one blocking main-loop iteration, and in such a
    // process nothing would ever wake it, so it would stay around for good.
    gtk_app.connect_handle_local_options(|app, _| {
        if app.register(gio::Cancellable::NONE).is_ok() && app.is_remote() {
            glib::timeout_add_local(Duration::from_millis(100), || glib::ControlFlow::Continue);
        }
        std::ops::ControlFlow::Continue(()) // Carry on as usual
    });

    let app = RelmApp::from_app(gtk_app);
    app.run::<ui::app::App>(());
}

#[cfg(test)]
mod tests {
    use super::wants_soup_http1;

    #[test]
    fn soup_http1_is_forced_unless_the_user_set_it() {
        assert!(wants_soup_http1(None));
        assert!(!wants_soup_http1(Some("0".into())));
        assert!(!wants_soup_http1(Some("1".into())));
    }
}
