#[macro_use]
extern crate tracing;

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::{env, mem};

use anyhow::bail;
use calloop::EventLoop;
use clap::{CommandFactory, Parser};
use clap_complete::Shell;
use clap_complete_nushell::Nushell;
use directories::ProjectDirs;
use neori::cli::{Cli, CompletionShell, Sub};
#[cfg(feature = "dbus")]
use neori::dbus;
use neori::ipc::client::handle_msg;
use neori::neori::State;
use neori::utils::spawning::{
    run_spawnserver, set_cloexec, store_and_increase_nofile_rlimit, CHILD_DISPLAY, CHILD_ENV,
    REMOVE_ENV_RUST_BACKTRACE, REMOVE_ENV_RUST_LIB_BACKTRACE,
};
use neori::utils::{cause_panic, version, watcher, xwayland, IS_SYSTEMD_SERVICE, NIRI_VERSION};
use neori_config::{Config, ConfigPath, PrintSink, ScriptHost};
use neori_ipc::socket::{NIRI_SOCKET_PATH_ENV, SOCKET_PATH_ENV};
use sd_notify::NotifyState;
use smithay::reexports::wayland_server::Display;
use tracing_subscriber::EnvFilter;

const DEFAULT_LOG_FILTER: &str = "neori=debug,smithay::backend::renderer::gles=error";

#[cfg(feature = "profile-with-tracy-allocations")]
#[global_allocator]
static GLOBAL: tracy_client::ProfiledAllocator<std::alloc::System> =
    tracy_client::ProfiledAllocator::new(std::alloc::System, 100);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if env::var_os("NOTIFY_SOCKET").is_some() {
        IS_SYSTEMD_SERVICE.store(true, Ordering::Relaxed);
    }

    // Want minimal overhead for spawnserver, so handle this early on before any other work setting
    // up the process is done.
    if std::env::args_os()
        .next()
        .is_some_and(|a| a == "neori-spawnserver")
    {
        return run_spawnserver().map_err(Into::into);
    }

    // Set backtrace defaults if not set.
    if env::var_os("RUST_BACKTRACE").is_none() {
        env::set_var("RUST_BACKTRACE", "1");
        REMOVE_ENV_RUST_BACKTRACE.store(true, Ordering::Relaxed);
    }
    if env::var_os("RUST_LIB_BACKTRACE").is_none() {
        env::set_var("RUST_LIB_BACKTRACE", "0");
        REMOVE_ENV_RUST_LIB_BACKTRACE.store(true, Ordering::Relaxed);
    }

    let directives = env::var("RUST_LOG").unwrap_or_else(|_| DEFAULT_LOG_FILTER.to_owned());
    let env_filter = EnvFilter::builder().parse_lossy(directives);
    tracing_subscriber::fmt()
        .compact()
        .with_writer(io::stderr)
        .with_env_filter(env_filter)
        .with_ansi_sanitization(false)
        .init();

    #[cfg(not(feature = "systemd"))]
    if IS_SYSTEMD_SERVICE.load(Ordering::Relaxed) {
        warn!(
            "running as a systemd service, but systemd support is compiled out. \
             Are you sure you did not forget to set `--features systemd`?"
        );
    }

    let cli = Cli::parse();

    if cli.session {
        // If we're starting as a session, assume that the intention is to start on a TTY unless
        // this is a WSL environment. Remove DISPLAY, WAYLAND_DISPLAY or WAYLAND_SOCKET from our
        // environment if they are set, since they will cause the winit backend to be selected
        // instead.
        if env::var_os("WSL_DISTRO_NAME").is_none() {
            if env::var_os("DISPLAY").is_some() {
                warn!("running as a session but DISPLAY is set, removing it");
                env::remove_var("DISPLAY");
            }
            if env::var_os("WAYLAND_DISPLAY").is_some() {
                warn!("running as a session but WAYLAND_DISPLAY is set, removing it");
                env::remove_var("WAYLAND_DISPLAY");
            }
            if env::var_os("WAYLAND_SOCKET").is_some() {
                warn!("running as a session but WAYLAND_SOCKET is set, removing it");
                env::remove_var("WAYLAND_SOCKET");
            }
        }

        // Set the current desktop for xdg-desktop-portal.
        env::set_var("XDG_CURRENT_DESKTOP", "neori");
        // Ensure the session type is set to Wayland for xdg-autostart and Qt apps.
        env::set_var("XDG_SESSION_TYPE", "wayland");
    }

    // Handle subcommands.
    if let Some(subcommand) = cli.subcommand {
        match subcommand {
            Sub::Validate { config } => {
                tracy_client::Client::start();

                config_path(config).load().config?;
                info!("config is valid");
                return Ok(());
            }
            Sub::Msg {
                msg,
                json,
                print_request,
            } => {
                handle_msg(msg, json, print_request)?;
                return Ok(());
            }
            Sub::Repl => {
                neori::ipc::repl::run()?;
                return Ok(());
            }
            Sub::Panic => cause_panic(),
            Sub::Completions { shell } => {
                match shell {
                    CompletionShell::Nushell => {
                        clap_complete::generate(
                            Nushell,
                            &mut Cli::command(),
                            "neori",
                            &mut io::stdout(),
                        );
                    }
                    other => {
                        let generator = Shell::try_from(other).unwrap();
                        let mut script = Vec::new();
                        clap_complete::generate(
                            generator,
                            &mut Cli::command(),
                            "neori",
                            &mut script,
                        );
                        let mut script = String::from_utf8(script).unwrap();
                        if generator == Shell::Zsh {
                            script = neori::cli::fix_zsh_completion(&script);
                        }
                        io::stdout().write_all(script.as_bytes())?;
                    }
                }
                return Ok(());
            }
        }
    }

    // Get NOTIFY_FD, remove it from environment, and mark the fd as CLOEXEC.
    // This must happen before starting the spawnserver so it doesn't inherit the fd.
    let notify_fd = notify_fd();

    // Needs to be done before starting Tracy, so that it applies to Tracy's threads.
    neori::utils::signals::block_early().unwrap();

    // Avoid starting Tracy for the `neori msg` code path since starting/stopping Tracy is a bit
    // slow.
    tracy_client::Client::start();

    // In on-demand mode, we must shut down Tracy manually to terminate the connection cleanly.
    // Do it from a Drop impl here, so that it runs after the Drop code for all of the state created
    // below, because some of those Drop impls themselves create Tracy spans.
    let _shutdown_tracy = ShutdownTracy;

    info!(
        "starting version {}, following niri {NIRI_VERSION}",
        &version()
    );

    // Load the config.
    let config_path = config_path(cli.config);
    env::remove_var("NEORI_CONFIG");
    let (config_created_at, config_load_result) = config_path.load_or_create_with_host();
    let config_errored = config_load_result.config.is_err();
    let (mut config, script_host) = config_load_result.config.unwrap_or_else(|err| {
        warn!("{err:?}");
        (Config::load_default(), ScriptHost::default())
    });
    let config_includes = config_load_result.includes;

    let environment = mem::take(&mut config.environment);
    *CHILD_ENV.write().unwrap() = environment.clone();

    store_and_increase_nofile_rlimit();

    // Create the main event loop.
    let mut event_loop = EventLoop::<State>::try_new().unwrap();

    // Handle Ctrl+C and other signals.
    neori::utils::signals::listen(&event_loop.handle());

    // Determine if we're starting in headless mode.
    let headless = env::var("NIRI_BACKEND")
        .or_else(|_| env::var("NEORI_BACKEND"))
        .map(|v| v.eq_ignore_ascii_case("headless"))
        .unwrap_or(false);

    if headless {
        info!("starting in headless mode");
    }

    // Create the compositor.
    let display = Display::new().unwrap();

    // Increase the buffer size so that it's harder to crash a frozen client with a 1000 Hz mouse.
    set_default_max_buffer_size(&display, 1024 * 1024);

    let mut state = State::new(
        config,
        event_loop.handle(),
        event_loop.get_signal(),
        display,
        headless,
        true,
        cli.session,
    )
    .unwrap();
    state.neori.config_environment = environment;
    state.install_script_host(script_host);

    // Route Lua `print(...)` to a log file under the XDG state dir. If opening
    // fails we warn once and leave the default stdout fallback in place.
    match open_lua_print_log() {
        Ok((sink, path)) => {
            info!("routing Lua print to {}", path.display());
            state.scripting.set_print_log(Arc::clone(&sink));
            state.print_log_sink = Some(sink);
            state.neori.config_error_notification.set_lua_log(path);
        }
        Err(err) => {
            warn!("could not open Lua print log: {err}");
        }
    }

    // Set WAYLAND_DISPLAY for children.
    let socket_name = state.neori.socket_name.as_deref().unwrap();
    env::set_var("WAYLAND_DISPLAY", socket_name);
    info!(
        "listening on Wayland socket: {}",
        socket_name.to_string_lossy()
    );

    // Set NEORI_SOCKET for children.
    if let Some(ipc) = &state.neori.ipc_server {
        let socket_path = ipc.socket_path.as_deref().unwrap();
        env::set_var(SOCKET_PATH_ENV, socket_path);
        env::set_var(NIRI_SOCKET_PATH_ENV, socket_path);
        info!("IPC listening on: {}", socket_path.to_string_lossy());
    }

    // Setup xwayland-satellite integration.
    xwayland::satellite::setup(&mut state);
    if let Some(satellite) = &state.neori.satellite {
        let name = satellite.display_name();
        *CHILD_DISPLAY.write().unwrap() = Some(name.to_owned());
        env::set_var("DISPLAY", name);
        info!("listening on X11 socket: {name}");
    } else {
        // Avoid spawning children in the host X11.
        env::remove_var("DISPLAY");
    }

    if cli.session {
        // We're starting as a session. Import our variables.
        import_environment();

        // Inhibit power key handling so we can suspend on it.
        #[cfg(feature = "dbus")]
        if !state.neori.config.borrow().input.disable_power_key_handling {
            if let Err(err) = state.neori.inhibit_power_key() {
                warn!("error inhibiting power key: {err:?}");
            }
        }
    }

    #[cfg(feature = "dbus")]
    dbus::DBusServers::start(&mut state, cli.session);

    #[cfg(feature = "dbus")]
    if cli.session {
        state.neori.a11y.start();
    }

    if env::var_os("NEORI_DISABLE_SYSTEM_MANAGER_NOTIFY").is_none_or(|x| x != "1") {
        // Notify systemd we're ready.
        if let Err(err) = sd_notify::notify(&[NotifyState::Ready]) {
            warn!("error notifying systemd: {err:?}");
        };

        // Send ready notification to the NOTIFY_FD file descriptor.
        if let Some(notify_fd) = notify_fd.transpose() {
            if let Err(err) = notify_fd.and_then(|mut n| Ok(n.write_all(b"READY=1\n")?)) {
                warn!("error notifying fd: {err:?}");
            }
        }
    } else {
        drop(notify_fd);
    }

    watcher::setup(&mut state, &config_path, config_includes);

    // Spawn commands from cli and fire the startup event.
    state.spawner.spawn(cli.command, None);

    state.fire_startup();

    // Show the config error notification right away if needed.
    if config_errored {
        state.neori.config_error_notification.show();
        state.ipc_config_loaded(true);
    } else if let Some(path) = config_created_at {
        state.neori.config_error_notification.show_created(path);
    }

    // Run the compositor.
    event_loop
        .run(None, &mut state, |state| state.refresh_and_flush_clients())
        .unwrap();

    // The event loop stopped: neori is about to exit.
    state.fire_lua_lifecycle_event("shutdown");

    Ok(())
}

fn import_environment() {
    let variables = [
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_TYPE",
        SOCKET_PATH_ENV,
        NIRI_SOCKET_PATH_ENV,
    ]
    .join(" ");

    let mut init_system_import = String::new();
    if cfg!(feature = "systemd") {
        write!(
            init_system_import,
            "systemctl --user import-environment {variables};"
        )
        .unwrap();
    }
    if cfg!(feature = "dinit") {
        write!(init_system_import, "dinitctl setenv {variables};").unwrap();
    }

    let rv = Command::new("/bin/sh")
        .args([
            "-c",
            &format!(
                "{init_system_import}\
                 hash dbus-update-activation-environment 2>/dev/null && \
                 dbus-update-activation-environment {variables}"
            ),
        ])
        .spawn();
    // Wait for the import process to complete, otherwise services will start too fast without
    // environment variables available.
    match rv {
        Ok(mut child) => match child.wait() {
            Ok(status) => {
                if !status.success() {
                    warn!("import environment shell exited with {status}");
                }
            }
            Err(err) => {
                warn!("error waiting for import environment shell: {err:?}");
            }
        },
        Err(err) => {
            warn!("error spawning shell to import environment: {err:?}");
        }
    }
}

fn env_config_path() -> Option<PathBuf> {
    env::var_os("NEORI_CONFIG")
        .filter(|x| !x.is_empty())
        .map(PathBuf::from)
}

fn default_config_path() -> Option<PathBuf> {
    let Some(dirs) = ProjectDirs::from("", "", "neori") else {
        warn!("error retrieving home directory");
        return None;
    };

    let mut path = dirs.config_dir().to_owned();
    path.push("config.lua");
    Some(path)
}

fn system_config_path() -> PathBuf {
    PathBuf::from("/etc/neori/config.lua")
}

/// Resolve the Lua `print(...)` log path, open it in append mode, and wrap it
/// as a [`PrintSink`] ready to install on a [`ScriptHost`].
///
/// The file lives under `ProjectDirs::state_dir()` (`~/.local/state/neori` on
/// Linux), falling back to the data-local dir if XDG state isn't available.
fn open_lua_print_log() -> Result<(PrintSink, PathBuf), String> {
    let dirs = ProjectDirs::from("", "", "neori")
        .ok_or_else(|| "home directory unavailable".to_string())?;
    let dir: &Path = dirs.state_dir().unwrap_or_else(|| dirs.data_local_dir());
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join("lua.log");
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let writer: Box<dyn Write + Send> = Box::new(BufWriter::new(file));
    Ok((Arc::new(Mutex::new(writer)), path))
}

fn config_path(cli_path: Option<PathBuf>) -> ConfigPath {
    if let Some(explicit) = cli_path.or_else(env_config_path) {
        return ConfigPath::Explicit(explicit);
    }

    let system_path = system_config_path();

    if let Some(user_path) = default_config_path() {
        ConfigPath::Regular {
            user_path,
            system_path,
        }
    } else {
        // Couldn't find the home directory, or whatever.
        ConfigPath::Explicit(system_path)
    }
}

fn notify_fd() -> anyhow::Result<Option<File>> {
    let var = env::var("NOTIFY_FD");
    env::remove_var("NOTIFY_FD");
    let fd = match var {
        Ok(notify_fd) => notify_fd.parse()?,
        Err(env::VarError::NotPresent) => return Ok(None),
        Err(err) => return Err(err.into()),
    };

    let fd = if fd >= 0 {
        unsafe { BorrowedFd::borrow_raw(fd) }
    } else {
        bail!("invalid NOTIFY_FD={fd}");
    };
    set_cloexec(fd)?;

    Ok(Some(unsafe { File::from_raw_fd(fd.as_raw_fd()) }))
}

// The wayland-server crate has set_default_max_buffer_size() under a libwayland_1_23 feature, but
// this hard-requires libwayland-server >= 1.23 which is not present on e.g. Ubuntu 24.04. Since
// calling this is an optional enhancement, do it optionally at runtime.
fn set_default_max_buffer_size(display: &Display<State>, size: usize) {
    use std::ffi::c_void;

    unsafe {
        // RTLD_NOLOAD ensures we only get a handle to the libwayland-server that wayland-rs has
        // already loaded into this process, rather than potentially pulling in a different copy.
        let lib = libc::dlopen(
            c"libwayland-server.so.0".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_NOLOAD,
        );
        if lib.is_null() {
            // It's not really expected that this can happen, maybe if some distro changes the
            // library name?
            warn!("cannot set default max buffer size: libwayland-server.so.0 is not loaded");
            return;
        }

        let sym = libc::dlsym(lib, c"wl_display_set_default_max_buffer_size".as_ptr());
        if sym.is_null() {
            // Expected on libwayland-server < 1.23.
            trace!("wl_display_set_default_max_buffer_size is missing; skipping");
        } else {
            let func: unsafe extern "C" fn(*mut c_void, libc::size_t) = std::mem::transmute(sym);
            let display_ptr = display.handle().backend_handle().display_ptr();
            func(display_ptr.cast(), size);
        }

        libc::dlclose(lib);
    }
}

struct ShutdownTracy;
impl Drop for ShutdownTracy {
    fn drop(&mut self) {
        #[cfg(feature = "profile-with-tracy-ondemand")]
        unsafe {
            tracy_client::sys::___tracy_shutdown_profiler();
        }
    }
}
