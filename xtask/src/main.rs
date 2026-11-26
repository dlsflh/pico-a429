//! Zero-dependency workspace automation tool for pico-429.
//!
//! Provides pre-build unused-dependency checks (`cargo-machete`), fast `dev` vs `release`
//! firmware/host builds, `debug-rtt` vs `no-debug` separation, SWD (`probe-rs`) debugging,
//! and buttonless BOOTSEL (`pico429 bootsel` + `picotool`) flashing.

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const FW_PACKAGE: &str = "pico-429-firmware";
const FW_TARGET: &str = "thumbv8m.main-none-eabihf";
const RP2350_CHIP: &str = "RP2350";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Profile {
    Dev,
    Release,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommonOpts {
    fix_deps: bool,
    skip_deps: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FwBuildOpts {
    profile: Profile,
    debug_rtt: bool,
    full_dwarf: bool,
    uf2: bool,
    common: CommonOpts,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FwDebugOpts {
    profile: Profile,
    full_dwarf: bool,
    probe: Option<String>,
    common: CommonOpts,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FwFlashOpts {
    profile: Profile,
    debug_rtt: bool,
    full_dwarf: bool,
    probe: Option<String>,
    use_swd: bool,
    port: Option<String>,
    uf2: bool,
    common: CommonOpts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostAction {
    Build,
    Test,
    Install,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Action {
    Help,
    DepsCheck,
    DepsFix,
    FwBuild(FwBuildOpts),
    FwDebug(FwDebugOpts),
    FwFlash(FwFlashOpts),
    Host {
        action: HostAction,
        release: bool,
        no_mcp: bool,
        common: CommonOpts,
    },
    Ci(CommonOpts),
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let action = match parse_args(&args) {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("error: {msg}\n");
            print_help();
            return ExitCode::from(2);
        }
    };

    let root = workspace_root();
    if let Err(err) = dispatch(&root, action) {
        eprintln!("\n[xtask] FAILED: {err}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask crate must reside inside workspace root")
        .to_path_buf()
}

fn parse_args(args: &[String]) -> Result<Action, String> {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        return Ok(Action::Help);
    }

    match args[0].as_str() {
        "deps" => match args.get(1).map(String::as_str) {
            Some("check") | None => Ok(Action::DepsCheck),
            Some("fix") => Ok(Action::DepsFix),
            Some(other) => Err(format!("unknown `deps` subcommand `{other}`")),
        },
        "fw" => parse_fw_args(&args[1..]),
        "host" => parse_host_args(&args[1..]),
        "ci" => {
            let mut common = CommonOpts {
                fix_deps: auto_prune_env(),
                skip_deps: false,
            };
            for arg in &args[1..] {
                parse_common_flag(arg, &mut common)?;
            }
            Ok(Action::Ci(common))
        }
        other => Err(format!("unknown subcommand `{other}`")),
    }
}

fn parse_fw_args(args: &[String]) -> Result<Action, String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err("missing `fw` subcommand (`build`, `debug`, or `flash`)".into());
    };
    let rest = &args[1..];
    let mut profile = match sub {
        "flash" => Profile::Release,
        _ => Profile::Dev,
    };
    let mut debug_override: Option<bool> = None;
    let mut full_dwarf = false;
    let mut uf2 = false;
    let mut probe = env::var("PROBE_RS_PROBE").ok().filter(|s| !s.is_empty());
    let mut use_swd = false;
    let mut port: Option<String> = None;
    let mut common = CommonOpts {
        fix_deps: auto_prune_env(),
        skip_deps: false,
    };

    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--dev" => profile = Profile::Dev,
            "--release" => profile = Profile::Release,
            "--debug-rtt" => debug_override = Some(true),
            "--no-debug" => debug_override = Some(false),
            "--full-dwarf" => full_dwarf = true,
            "--uf2" => uf2 = true,
            "--swd" => use_swd = true,
            "--bootsel" => use_swd = false,
            "--probe" => {
                i += 1;
                let val = rest
                    .get(i)
                    .ok_or_else(|| "--probe requires a probe selector value".to_string())?;
                probe = Some(val.clone());
                use_swd = true;
            }
            "--port" => {
                i += 1;
                let val = rest
                    .get(i)
                    .ok_or_else(|| "--port requires a serial port value".to_string())?;
                port = Some(val.clone());
            }
            other => parse_common_flag(other, &mut common)?,
        }
        i += 1;
    }

    // Default policy: dev builds enable debug-rtt; release builds disable debug-rtt.
    let debug_rtt = debug_override.unwrap_or(profile == Profile::Dev);

    match sub {
        "build" => Ok(Action::FwBuild(FwBuildOpts {
            profile,
            debug_rtt,
            full_dwarf,
            uf2,
            common,
        })),
        "debug" => {
            if debug_override == Some(false) {
                return Err("`fw debug` requires RTT debugging; use `fw flash --swd --no-debug` to flash without RTT".into());
            }
            Ok(Action::FwDebug(FwDebugOpts {
                profile,
                full_dwarf,
                probe,
                common,
            }))
        }
        "flash" => Ok(Action::FwFlash(FwFlashOpts {
            profile,
            debug_rtt,
            full_dwarf,
            probe,
            use_swd,
            port,
            uf2,
            common,
        })),
        other => Err(format!("unknown `fw` subcommand `{other}`")),
    }
}

fn parse_host_args(args: &[String]) -> Result<Action, String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err("missing `host` subcommand (`build`, `test`, or `install`)".into());
    };
    let action = match sub {
        "build" => HostAction::Build,
        "test" => HostAction::Test,
        "install" => HostAction::Install,
        other => return Err(format!("unknown `host` subcommand `{other}`")),
    };

    let mut release = false;
    let mut no_mcp = false;
    let mut common = CommonOpts {
        fix_deps: auto_prune_env(),
        skip_deps: false,
    };
    for arg in &args[1..] {
        match arg.as_str() {
            "--release" => release = true,
            "--dev" => release = false,
            "--no-mcp" => no_mcp = true,
            other => parse_common_flag(other, &mut common)?,
        }
    }
    Ok(Action::Host {
        action,
        release,
        no_mcp,
        common,
    })
}

fn parse_common_flag(arg: &str, common: &mut CommonOpts) -> Result<(), String> {
    match arg {
        "--fix-deps" => common.fix_deps = true,
        "--skip-deps" => common.skip_deps = true,
        other => return Err(format!("unknown flag `{other}`")),
    }
    Ok(())
}

fn auto_prune_env() -> bool {
    matches!(
        env::var("PICO429_AUTO_PRUNE").as_deref(),
        Ok("1" | "true" | "TRUE")
    )
}

fn dispatch(root: &Path, action: Action) -> Result<(), String> {
    match action {
        Action::Help => {
            print_help();
            Ok(())
        }
        Action::DepsCheck => run_machete(root, false),
        Action::DepsFix => run_machete(root, true),
        Action::FwBuild(opts) => {
            ensure_deps_clean(root, &opts.common)?;
            build_firmware(
                root,
                opts.profile,
                opts.debug_rtt,
                opts.full_dwarf,
                opts.uf2,
            )
            .map(|_| ())
        }
        Action::FwDebug(opts) => {
            ensure_deps_clean(root, &opts.common)?;
            let elf = build_firmware(root, opts.profile, true, opts.full_dwarf, false)?;
            probe_rs_run(root, &elf, opts.probe.as_deref())
        }
        Action::FwFlash(opts) => {
            ensure_deps_clean(root, &opts.common)?;
            let elf = build_firmware(
                root,
                opts.profile,
                opts.debug_rtt,
                opts.full_dwarf,
                opts.uf2,
            )?;
            if opts.use_swd {
                probe_rs_flash(root, &elf, opts.probe.as_deref())
            } else {
                picotool_flash(root, &elf, opts.port.as_deref())
            }
        }
        Action::Host {
            action,
            release,
            no_mcp,
            common,
        } => {
            ensure_deps_clean(root, &common)?;
            run_host(root, action, release, no_mcp)
        }
        Action::Ci(common) => {
            ensure_deps_clean(root, &common)?;
            run_host(root, HostAction::Test, false, false)?;
            run_host(root, HostAction::Build, false, true)?;
            build_firmware(root, Profile::Dev, true, false, false)?;
            build_firmware(root, Profile::Release, false, false, false)?;
            Ok(())
        }
    }
}

fn ensure_deps_clean(root: &Path, common: &CommonOpts) -> Result<(), String> {
    if common.skip_deps {
        println!("[xtask] Skipping dependency check (--skip-deps).");
        return Ok(());
    }
    run_machete(root, common.fix_deps)
}

fn run_machete(root: &Path, fix: bool) -> Result<(), String> {
    let mut cmd = Command::new("cargo-machete");
    cmd.current_dir(root).arg("--skip-target-dir");
    if fix {
        cmd.arg("--fix");
    }
    println!(
        "[xtask] Running `cargo-machete --skip-target-dir{}`...",
        if fix { " --fix" } else { "" }
    );

    let output = cmd.output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "`cargo-machete` is not installed. Run `cargo install cargo-machete --locked` (or pass `--skip-deps`).".to_string()
        } else {
            format!("failed to invoke `cargo-machete`: {e}")
        }
    })?;

    if !output.stdout.is_empty() {
        print!("{}", String::from_utf8_lossy(&output.stdout));
    }
    if !output.stderr.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
    }

    if output.status.success() {
        return Ok(());
    }

    if output.status.code() == Some(2) {
        return Err("`cargo-machete` encountered an execution error (exit code 2)".into());
    }

    if fix {
        // Re-verify after `--fix` to confirm everything remaining is clean.
        let recheck = Command::new("cargo-machete")
            .current_dir(root)
            .arg("--skip-target-dir")
            .status()
            .map_err(|e| format!("failed to re-run `cargo-machete`: {e}"))?;
        if recheck.success() {
            println!("[xtask] Unused dependencies pruned cleanly.");
            return Ok(());
        }
        return Err("unused dependencies remain after `cargo-machete --fix`".into());
    }

    Err("unused dependencies detected. Re-run with `--fix-deps` or `cargo xtask deps fix` to auto-remove them.".into())
}

fn build_firmware(
    root: &Path,
    profile: Profile,
    debug_rtt: bool,
    full_dwarf: bool,
    uf2: bool,
) -> Result<PathBuf, String> {
    let profile_str = match profile {
        Profile::Dev => "dev",
        Profile::Release => "release",
    };
    let mode_str = if debug_rtt { "debug-rtt" } else { "no-debug" };
    println!("[xtask] Building firmware ({profile_str}, {mode_str})...");

    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args(["build", "-p", FW_PACKAGE, "--target", FW_TARGET]);
    if profile == Profile::Release {
        cmd.arg("--release");
    }
    if debug_rtt {
        cmd.args(["--features", "debug-rtt"]);
    }
    if full_dwarf && profile == Profile::Dev {
        cmd.env("CARGO_PROFILE_DEV_DEBUG", "2");
    }

    run_checked(&mut cmd, "firmware cargo build")?;

    let profile_dir = match profile {
        Profile::Dev => "debug",
        Profile::Release => "release",
    };
    let elf = root
        .join("target")
        .join(FW_TARGET)
        .join(profile_dir)
        .join(FW_PACKAGE);

    if uf2 {
        let uf2_name = if debug_rtt {
            "pico429-debug.uf2"
        } else {
            "pico429.uf2"
        };
        let uf2_path = root.join(uf2_name);
        println!("[xtask] Converting ELF to {}...", uf2_path.display());
        let mut conv = Command::new("picotool");
        conv.current_dir(root).args([
            "uf2",
            "convert",
            &elf.to_string_lossy(),
            "-t",
            "elf",
            &uf2_path.to_string_lossy(),
        ]);
        run_checked(&mut conv, "picotool uf2 convert")?;
    }

    Ok(elf)
}

fn probe_rs_run(root: &Path, elf: &Path, probe: Option<&str>) -> Result<(), String> {
    println!("[xtask] Flashing and attaching RTT via probe-rs...");
    let mut cmd = Command::new("probe-rs");
    cmd.current_dir(root).args([
        "run",
        "--chip",
        RP2350_CHIP,
        "--protocol",
        "swd",
        "--speed",
        "1000",
    ]);
    if let Some(p) = probe {
        cmd.args(["--probe", p]);
    }
    cmd.arg(elf);
    run_checked(&mut cmd, "probe-rs run")
}

fn probe_rs_flash(root: &Path, elf: &Path, probe: Option<&str>) -> Result<(), String> {
    println!("[xtask] Downloading firmware via probe-rs (no RTT attach)...");
    let mut dl = Command::new("probe-rs");
    dl.current_dir(root).args([
        "download",
        "--chip",
        RP2350_CHIP,
        "--protocol",
        "swd",
        "--speed",
        "1000",
    ]);
    if let Some(p) = probe {
        dl.args(["--probe", p]);
    }
    dl.arg(elf);
    run_checked(&mut dl, "probe-rs download")?;

    let mut rst = Command::new("probe-rs");
    rst.current_dir(root).args([
        "reset",
        "--chip",
        RP2350_CHIP,
        "--protocol",
        "swd",
        "--speed",
        "1000",
    ]);
    if let Some(p) = probe {
        rst.args(["--probe", p]);
    }
    run_checked(&mut rst, "probe-rs reset")
}

fn picotool_flash(root: &Path, elf: &Path, port: Option<&str>) -> Result<(), String> {
    if !is_bootsel_ready() {
        println!(
            "[xtask] No RP2350 BOOTSEL device detected; triggering software reboot via `pico429 bootsel`..."
        );
        let status = match run_installed_pico429_bootsel(port) {
            Some(Ok(s)) => s,
            Some(Err(e)) => return Err(e),
            None => {
                let mut cmd = Command::new("cargo");
                cmd.current_dir(root)
                    .args(["run", "-p", "pico429", "--no-default-features", "--"]);
                if let Some(p) = port {
                    cmd.args(["--port", p]);
                }
                cmd.arg("bootsel");
                cmd.status()
                    .map_err(|e| format!("failed to run `pico429 bootsel`: {e}"))?
            }
        };
        if !status.success() {
            return Err("device is neither in BOOTSEL mode nor reachable via `pico429 bootsel` (hold BOOTSEL and replug USB)".into());
        }

        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if is_bootsel_ready() {
                break;
            }
            thread::sleep(Duration::from_millis(250));
        }
        if !is_bootsel_ready() {
            return Err("timed out waiting for RP2350 USB BOOTSEL device to enumerate".into());
        }
    }

    println!("[xtask] Flashing ELF via picotool and rebooting...");
    let mut load = Command::new("picotool");
    load.current_dir(root)
        .args(["load", "-t", "elf", &elf.to_string_lossy(), "-x"]);
    run_checked(&mut load, "picotool load -x")
}

fn run_installed_pico429_bootsel(
    port: Option<&str>,
) -> Option<Result<std::process::ExitStatus, String>> {
    let mut cmd = Command::new("pico429");
    if let Some(p) = port {
        cmd.args(["--port", p]);
    }
    cmd.arg("bootsel");
    match cmd.status() {
        Ok(s) => Some(Ok(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => Some(Err(format!("failed to invoke installed `pico429`: {e}"))),
    }
}

fn is_bootsel_ready() -> bool {
    Command::new("picotool")
        .arg("info")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn run_host(root: &Path, action: HostAction, release: bool, no_mcp: bool) -> Result<(), String> {
    if action == HostAction::Test {
        let mut core_cmd = Command::new("cargo");
        core_cmd
            .current_dir(root)
            .args(["test", "-p", "arinc429-core"]);
        if release {
            core_cmd.arg("--release");
        }
        run_checked(&mut core_cmd, "arinc429-core tests")?;

        let mut host_cmd = Command::new("cargo");
        host_cmd.current_dir(root).args(["test", "-p", "pico429"]);
        if release {
            host_cmd.arg("--release");
        }
        if no_mcp {
            host_cmd.arg("--no-default-features");
        }
        return run_checked(&mut host_cmd, "pico429 tests");
    }

    let mut cmd = Command::new("cargo");
    cmd.current_dir(root);
    match action {
        HostAction::Build => {
            cmd.args(["build", "-p", "pico429"]);
            if release {
                cmd.arg("--release");
            }
            if no_mcp {
                cmd.arg("--no-default-features");
            }
        }
        HostAction::Install => {
            cmd.args(["install", "--path", "crates/pico429"]);
            if no_mcp {
                cmd.arg("--no-default-features");
            }
        }
        HostAction::Test => unreachable!(),
    }
    run_checked(&mut cmd, "host cargo command")
}

fn run_checked(cmd: &mut Command, label: &str) -> Result<(), String> {
    let status = cmd
        .status()
        .map_err(|e| format!("failed to spawn {label}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{label} exited with status {status}"))
    }
}

fn print_help() {
    println!(
        "\
pico-429 xtask automation

USAGE:
    cargo xtask <COMMAND> [OPTIONS]

COMMANDS:
    deps check                  Scan workspace for unused dependencies (`cargo machete`)
    deps fix                    Auto-remove unused dependencies (`cargo machete --fix`)

    fw build [OPTIONS]          Build firmware (dev defaults to --debug-rtt; release defaults to --no-debug)
    fw debug [OPTIONS]          Build firmware with RTT & run via probe-rs SWD (defaults to dev)
    fw flash [OPTIONS]          Build & flash firmware (defaults to release + no-debug + BOOTSEL picotool)

    host build [--release] [--no-mcp]  Build host binary (`pico429`, `--no-mcp` skips rmcp/schemars)
    host test  [--release] [--no-mcp]  Run `arinc429-core` & `pico429` unit/integration tests
    host install [--no-mcp]            Install `pico429` globally (`cargo install --path crates/pico429`)

    ci                          Run dependency check, host/core tests, and both fw debug/release builds

FIRMWARE OPTIONS:
    --dev / --release           Select Cargo dev (fast compile) or release (size/LTO) profile
    --debug-rtt / --no-debug    Force-enable or force-disable defmt/RTT/panic-probe
    --full-dwarf                Use debug=2 instead of line-tables-only for GDB inspection
    --uf2                       Also convert built ELF into `.uf2` via picotool
    --swd                       Flash via probe-rs without attaching RTT (in `fw flash`)
    --bootsel                   Flash via `pico429 bootsel` + `picotool load -x` (default in `fw flash`)
    --probe <SPEC>              Select SWD probe (overrides PROBE_RS_PROBE env var)
    --port <PORT>               Serial port passed to `pico429 bootsel`

DEPENDENCY CHECK OPTIONS:
    --fix-deps                  Auto-run `cargo machete --fix` before building (or set PICO429_AUTO_PRUNE=1)
    --skip-deps                 Skip pre-build `cargo machete` check"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn fw_defaults_couple_debug_to_dev_and_nodebug_to_release() {
        let Action::FwBuild(dev_opts) = parse_args(&s(&["fw", "build"])).unwrap() else {
            panic!("expected FwBuild");
        };
        assert_eq!(dev_opts.profile, Profile::Dev);
        assert!(dev_opts.debug_rtt);

        let Action::FwBuild(rel_opts) = parse_args(&s(&["fw", "build", "--release"])).unwrap()
        else {
            panic!("expected FwBuild");
        };
        assert_eq!(rel_opts.profile, Profile::Release);
        assert!(!rel_opts.debug_rtt);

        let Action::FwFlash(flash_opts) = parse_args(&s(&["fw", "flash"])).unwrap() else {
            panic!("expected FwFlash");
        };
        assert_eq!(flash_opts.profile, Profile::Release);
        assert!(!flash_opts.debug_rtt);
        assert!(!flash_opts.use_swd);
    }

    #[test]
    fn fw_explicit_flags_override_defaults() {
        let Action::FwBuild(dev_nodebug) =
            parse_args(&s(&["fw", "build", "--dev", "--no-debug"])).unwrap()
        else {
            panic!("expected FwBuild");
        };
        assert_eq!(dev_nodebug.profile, Profile::Dev);
        assert!(!dev_nodebug.debug_rtt);

        let Action::FwFlash(rel_debug) = parse_args(&s(&[
            "fw",
            "flash",
            "--release",
            "--debug-rtt",
            "--probe",
            "1234",
        ]))
        .unwrap() else {
            panic!("expected FwFlash");
        };
        assert_eq!(rel_debug.profile, Profile::Release);
        assert!(rel_debug.debug_rtt);
        assert!(rel_debug.use_swd);
        assert_eq!(rel_debug.probe.as_deref(), Some("1234"));
    }

    #[test]
    fn fw_debug_rejects_no_debug_flag() {
        assert!(parse_args(&s(&["fw", "debug", "--no-debug"])).is_err());
    }

    #[test]
    fn host_supports_no_mcp_flag() {
        let Action::Host {
            action,
            release,
            no_mcp,
            ..
        } = parse_args(&s(&["host", "build", "--no-mcp", "--release"])).unwrap()
        else {
            panic!("expected Host");
        };
        assert_eq!(action, HostAction::Build);
        assert!(release);
        assert!(no_mcp);
    }
}
