#![forbid(unsafe_code)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // While staging an update, the updater prewarms the staged executable by
    // running `<staged>\nullpunkt.exe --version` before the user clicks Update.
    // It must print the banner and exit, never open a window. Only argv[1] is
    // matched: the `--apply-update` supervisor command line carries its own
    // `--version <x>` further along and must keep working.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == std::ffi::OsStr::new("--version"))
    {
        use std::io::Write as _;
        // Release builds use `windows_subsystem = "windows"`, so stdout may be
        // absent or null: ignore write errors (`println!` can panic).
        let _ = writeln!(
            std::io::stdout(),
            "{}",
            nullpunkt_app::updates::version_banner()
        );
        return;
    }
    // The Windows installer/uninstaller (`--install-windows`, `--uninstall`,
    // double-clicked `win-setup` overlay) and the out-of-process self-update
    // supervisor (`--apply-update`) must run before anything else: before
    // `--mcp` handling, logging, and Rune initialization.
    #[cfg(windows)]
    {
        nullpunkt_app::updates::run_installer_if_asked();
        nullpunkt_app::updates::run_supervisor_if_asked();
    }
    nullpunkt_app::record_boot();
    // `nullpunkt --mcp` is the stdio bridge spawned by MCP clients. It must
    // not initialize Rune or logging (stdout is the MCP channel).
    if std::env::args_os()
        .skip(1)
        .any(|arg| arg == std::ffi::OsStr::new("--mcp"))
    {
        std::process::exit(app_core::mcp::bridge::run());
    }
    app_core::init_logging();
    nullpunkt_app::run();
}
