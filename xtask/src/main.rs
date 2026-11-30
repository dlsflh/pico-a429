//! Zero-dependency workspace automation tool for pico-429.
//!
//! Provides pre-build unused-dependency checks (`cargo-machete`), fast `dev` vs `release`
//! firmware/host builds, `debug-rtt` vs `no-debug` separation, SWD (`probe-rs`) debugging,
//! and buttonless BOOTSEL (`pico429 bootsel` + `picotool`) flashing.

use std::collections::BTreeSet;
use std::env;
use std::fs;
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
    Lint(CommonOpts),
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
        "lint" => {
            let mut common = CommonOpts {
                fix_deps: auto_prune_env(),
                skip_deps: false,
            };
            for arg in &args[1..] {
                parse_common_flag(arg, &mut common)?;
            }
            Ok(Action::Lint(common))
        }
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
        Action::Lint(common) => {
            ensure_deps_clean(root, &common)?;
            run_lint(root)
        }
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
            run_lint(root)?;
            run_host(root, HostAction::Test, false, false)?;
            let mut xtask_test = Command::new("cargo");
            xtask_test.current_dir(root).args(["test", "-p", "xtask"]);
            run_checked(&mut xtask_test, "xtask tests")?;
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

fn probe_rs_cmd(root: &Path, subcmd: &str, probe: Option<&str>) -> Command {
    let mut cmd = Command::new("probe-rs");
    cmd.current_dir(root).args([
        subcmd,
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
    cmd
}

fn probe_rs_run(root: &Path, elf: &Path, probe: Option<&str>) -> Result<(), String> {
    println!("[xtask] Flashing and attaching RTT via probe-rs...");
    let mut cmd = probe_rs_cmd(root, "run", probe);
    cmd.arg(elf);
    run_checked(&mut cmd, "probe-rs run")
}

fn probe_rs_flash(root: &Path, elf: &Path, probe: Option<&str>) -> Result<(), String> {
    println!("[xtask] Downloading firmware via probe-rs (no RTT attach)...");
    let mut dl = probe_rs_cmd(root, "download", probe);
    dl.arg(elf);
    run_checked(&mut dl, "probe-rs download")?;

    let mut rst = probe_rs_cmd(root, "reset", probe);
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

fn run_lint(root: &Path) -> Result<(), String> {
    println!("[xtask] Running `cargo fmt --all -- --check`...");
    let mut fmt_cmd = Command::new("cargo");
    fmt_cmd
        .current_dir(root)
        .args(["fmt", "--all", "--", "--check"]);
    run_checked(&mut fmt_cmd, "cargo fmt --check")?;

    println!("[xtask] Auditing bidirectional protocol opcode usage...");
    audit_protocol_opcodes(root)?;

    let clippy_matrix: &[(&str, &[&str])] = &[
        (
            "clippy (arinc429-core, xtask)",
            &[
                "clippy",
                "-p",
                "arinc429-core",
                "-p",
                "xtask",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
        ),
        (
            "clippy (pico429 --bins)",
            &["clippy", "-p", "pico429", "--bins", "--", "-D", "warnings"],
        ),
        (
            "clippy (pico429 --all-targets)",
            &[
                "clippy",
                "-p",
                "pico429",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
        ),
        (
            "clippy (pico429 --no-default-features --bins)",
            &[
                "clippy",
                "-p",
                "pico429",
                "--no-default-features",
                "--bins",
                "--",
                "-D",
                "warnings",
            ],
        ),
        (
            "clippy (firmware no-debug)",
            &[
                "clippy", "-p", FW_PACKAGE, "--target", FW_TARGET, "--", "-D", "warnings",
            ],
        ),
        (
            "clippy (firmware debug-rtt)",
            &[
                "clippy",
                "-p",
                FW_PACKAGE,
                "--target",
                FW_TARGET,
                "--features",
                "debug-rtt",
                "--",
                "-D",
                "warnings",
            ],
        ),
    ];

    for &(label, args) in clippy_matrix {
        println!("[xtask] Running `{label}`...");
        let mut cmd = Command::new("cargo");
        cmd.current_dir(root).args(args);
        run_checked(&mut cmd, label)?;
    }

    Ok(())
}

fn strip_line_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    for line in src.lines() {
        out.push_str(line.split("//").next().unwrap_or(""));
        out.push('\n');
    }
    out
}

fn collect_rs_sources(dir: &Path, out: &mut String) -> Result<(), String> {
    let entries =
        fs::read_dir(dir).map_err(|e| format!("failed to read {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("failed to read dir entry: {e}"))?;
        let path = entry.path();
        if path.is_dir() {
            collect_rs_sources(&path, out)?;
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            let content = fs::read_to_string(&path)
                .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
            out.push_str(&content);
            out.push('\n');
        }
    }
    Ok(())
}

fn extract_opcodes_from_protocol(protocol_src: &str) -> Result<Vec<String>, String> {
    let start = protocol_src
        .find("pub mod opcodes {")
        .ok_or_else(|| "could not locate `pub mod opcodes {` in protocol.rs".to_string())?;
    let body = &protocol_src[start + "pub mod opcodes {".len()..];
    let end = body
        .find("\n}")
        .ok_or_else(|| "could not locate closing `}` of `pub mod opcodes`".to_string())?;
    let block = &body[..end];

    let mut groups = BTreeSet::new();
    for line in block.lines() {
        let code = line.split("//").next().unwrap_or("").trim();
        let Some(rest) = code.strip_prefix("pub const ") else {
            continue;
        };
        let Some((name, rhs)) = rest.split_once(':') else {
            continue;
        };
        if !rhs.trim_start().starts_with("u8") {
            continue;
        }
        let name = name.trim();
        if name == "SET_PASS_MASK_BASE" || name.starts_with("SET_PASS_MASK_") {
            groups.insert("SET_PASS_MASK".to_string());
        } else {
            groups.insert(name.to_string());
        }
    }

    if groups.is_empty() {
        return Err("no opcode constants found in `pub mod opcodes`".into());
    }
    Ok(groups.into_iter().collect())
}

fn has_opcode_reference(src: &str, group: &str) -> bool {
    if group == "SET_PASS_MASK" {
        return src.contains("opcodes::SET_PASS_MASK_");
    }
    let needle = format!("opcodes::{group}");
    let mut rest = src;
    while let Some(pos) = rest.find(&needle) {
        let after = &rest[pos + needle.len()..];
        let next_is_ident = after
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !next_is_ident {
            return true;
        }
        rest = after;
    }
    false
}

fn audit_protocol_opcodes_with_sources(
    protocol_src: &str,
    host_src: &str,
    fw_src: &str,
) -> Result<(), String> {
    let opcodes = extract_opcodes_from_protocol(protocol_src)?;
    let host_code = strip_line_comments(host_src);
    let fw_code = strip_line_comments(fw_src);
    let mut violations = Vec::new();
    for op in opcodes {
        let in_host = has_opcode_reference(&host_code, &op);
        let in_fw = has_opcode_reference(&fw_code, &op);
        if !in_host || !in_fw {
            violations.push(format!("{op} (host={in_host}, firmware={in_fw})"));
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "dead or one-sided protocol opcodes detected: {}",
            violations.join(", ")
        ))
    }
}

fn audit_protocol_opcodes(root: &Path) -> Result<(), String> {
    let protocol_path = root.join("crates/arinc429-core/src/protocol.rs");
    let protocol_src = fs::read_to_string(&protocol_path)
        .map_err(|e| format!("failed to read {}: {e}", protocol_path.display()))?;

    let mut host_src = String::new();
    collect_rs_sources(&root.join("crates/pico429/src"), &mut host_src)?;

    let mut fw_src = String::new();
    collect_rs_sources(&root.join("crates/firmware/src"), &mut fw_src)?;

    audit_protocol_opcodes_with_sources(&protocol_src, &host_src, &fw_src)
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

    lint                        Run fmt check, protocol opcode audit, and clippy `-D warnings`
    ci                          Run deps check, lint, tests, host `--no-mcp`, and fw dev/release builds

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

    #[test]
    fn lint_subcommand_parses_common_flags() {
        let Action::Lint(opts) = parse_args(&s(&["lint", "--skip-deps"])).unwrap() else {
            panic!("expected Lint");
        };
        assert!(opts.skip_deps);
    }

    #[test]
    fn opcode_audit_passes_on_workspace_and_catches_one_sided_opcodes() {
        let root = workspace_root();
        audit_protocol_opcodes(&root).expect("workspace opcodes should be used by both sides");

        let proto = "pub mod opcodes {\n    pub const PING: u8 = 0x01;\n    pub const DEAD_OP: u8 = 0x0C;\n}\n";
        let host = "// opcodes::DEAD_OP\nlet _ = opcodes::PING;";
        let fw = "match op { opcodes::PING => {}, opcodes::DEAD_OP => {} }";
        let err = audit_protocol_opcodes_with_sources(proto, host, fw).unwrap_err();
        assert!(err.contains("DEAD_OP (host=false, firmware=true)"));

        // Prefix collision (`opcodes::PING_EXTRA` must not satisfy `PING`)
        let err_prefix = audit_protocol_opcodes_with_sources(
            "pub mod opcodes {\n    pub const PING: u8 = 0x01;\n}\n",
            "let _ = opcodes::PING_EXTRA;",
            "opcodes::PING => {}",
        )
        .unwrap_err();
        assert!(err_prefix.contains("PING (host=false, firmware=true)"));
    }
}
