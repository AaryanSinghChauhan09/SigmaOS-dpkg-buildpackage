//! dpkg-buildpackage — faithful port of the reference perl script
//! (dpkg 1.22.6).
//!
//! Replicates: `Dpkg::Conf` config injection, `Dpkg::BuildOptions`
//! (DEB_BUILD_OPTIONS), vendor hooks (`update-buildopts`,
//! `update-buildprofiles`, `sanitize-environment`,
//! `register-custom-fields`), build profiles, `changelog_parse()`
//! (first entry of debian/changelog), debian/control sanity fields,
//! `Dpkg::Version::version_check`, the `dpkg-architecture -f`
//! environment import, `Dpkg::OpenPGP` backend selection + inline
//! signing, `Dpkg::BuildTypes` state machine, rules-requires-root
//! parsing, the hook/run_cmd pipeline, and the
//! dpkg-source/checkbuilddeps/genbuildinfo/genchanges orchestration
//! with perl `$?`/`$!` exit semantics.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{IsTerminal, Read, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;

use sigmaos_dpkg_buildapi::get_build_api_level;
use sigmaos_dpkg_genchanges::{parse_stanzas, ControlInfo, Fields};
use sigmaos_dpkg_shlibs as dp;

pub const PROGVERSION: &str = "1.22.6";
pub const BUILD_DEFAULT: u32 = 1;
pub const BUILD_SOURCE: u32 = 2;
pub const BUILD_ARCH_DEP: u32 = 4;
pub const BUILD_ARCH_INDEP: u32 = 8;
pub const BUILD_BINARY: u32 = BUILD_ARCH_DEP | BUILD_ARCH_INDEP;
pub const BUILD_FULL: u32 = BUILD_BINARY | BUILD_SOURCE;

// ---------------------------------------------------------------------
// perl globals mirrored as process state
// ---------------------------------------------------------------------

static BUILD_TYPE: AtomicU32 = AtomicU32::new(BUILD_FULL | BUILD_DEFAULT);
static BUILD_OPTION: Mutex<Option<String>> = Mutex::new(None);
static LAST_WAIT: Mutex<WaitStatus> = Mutex::new(WaitStatus::Exited(0));
static DIAG_DONE: AtomicBool = AtomicBool::new(false);
thread_local! {
    static PROG0: std::cell::RefCell<String> =
        const { std::cell::RefCell::new(String::new()) };
}

/// perl `$?` — the last wait status.
#[derive(Clone, Copy, Debug)]
enum WaitStatus {
    Exited(i32),
    Signaled(i32),
    /// system()/exec failure: perl leaves `$?` at -1.
    Failed,
}

impl WaitStatus {
    fn is_success(&self) -> bool {
        matches!(self, WaitStatus::Exited(0))
    }
}

fn from_exit(st: ExitStatus) -> WaitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(c) = st.code() {
            WaitStatus::Exited(c)
        } else if let Some(s) = st.signal() {
            WaitStatus::Signaled(s)
        } else {
            WaitStatus::Failed
        }
    }
    #[cfg(not(unix))]
    {
        st.code().map_or(WaitStatus::Failed, WaitStatus::Exited)
    }
}

fn set_wait(st: WaitStatus) {
    *LAST_WAIT.lock().unwrap() = st;
}

fn wait_status() -> WaitStatus {
    *LAST_WAIT.lock().unwrap()
}

/// perl `die` exit status: decoded `$?` when a child status is
/// pending (exit code, or 128+signal), else `$!` when nonzero, else
/// 255. `$?` == 0 (Exited(0)) is falsy → falls through to `$!`.
fn die_exit() -> ! {
    // perl die: `$!` wins when nonzero; else decoded `$?`; else 255.
    let e = dp::last_errno();
    if e != 0 {
        std::process::exit(e);
    }
    let n = match wait_status() {
        WaitStatus::Exited(c) if c != 0 => c,
        WaitStatus::Signaled(s) => 128 + s,
        _ => 255,
    };
    std::process::exit(n);
}

// ---------------------------------------------------------------------
// diagnostics
// ---------------------------------------------------------------------

fn note_diag() {
    DIAG_DONE.store(true, Ordering::Relaxed);
}

fn warning(msg: &str) {
    note_diag();
    dp::warning(msg);
}

fn warningf(fmt: &str, args: &[&str]) {
    note_diag();
    dp::warningf(fmt, args);
}

fn info(msg: &str) {
    note_diag();
    dp::info(msg);
}

fn errormsg(msg: &str) {
    note_diag();
    dp::errormsg(msg);
}

fn error(msg: &str) -> ! {
    note_diag();
    dp::errormsg(msg);
    die_exit()
}

/// perl sprintf("%s"/"%d") formatting (args already strings).
fn sprintf2(fmt: &str, args: &[&str]) -> String {
    let mut m = String::new();
    let mut it = args.iter();
    let mut chars = fmt.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.next() {
                Some('%') => m.push('%'),
                Some('s') | Some('d') | Some('i') => {
                    m.push_str(it.next().copied().unwrap_or(""));
                }
                _ => m.push('%'),
            }
        } else {
            m.push(c);
        }
    }
    m
}

fn errorf(fmt: &str, args: &[&str]) -> ! {
    note_diag();
    dp::errormsg(&sprintf2(fmt, args));
    die_exit()
}

fn syserr(msg: &str) -> ! {
    note_diag();
    let errno = dp::errno_string();
    let full = if errno.is_empty() {
        format!("{msg}: ")
    } else {
        format!("{msg}: {errno}")
    };
    dp::errormsg(&full);
    die_exit()
}

/// `usageerr` — report error + "Use --help" + exit 2.
fn usageerr(msg: &str) -> ! {
    note_diag();
    errormsg(msg);
    eprintln!();
    eprintln!("Use --help for program usage information.");
    std::process::exit(2);
}

/// perl truthiness: undef/''/'0' are false.
fn perl_true(v: &str) -> bool {
    !v.is_empty() && v != "0"
}

// perl sprintf "%s" arg lists already formatted by callers.

/// `$!`-aware die exit after an external-crate Die (diagnostic already
/// printed): `$!` when nonzero else 255; if this was the run's first
/// diagnostic and the color probe would set ENOTTY, use 25.
fn die_after_external() -> ! {
    let n = if !DIAG_DONE.load(Ordering::Relaxed) && first_probe_would_set_entty() {
        25
    } else {
        dp::last_errno()
    };
    note_diag();
    std::process::exit(if n != 0 { n } else { 255 });
}

/// Would the setup_color auto probe set $! = ENOTTY? (non-tty stdout
/// probe fails → stderr probed; only when DPKG_COLORS=auto.)
fn first_probe_would_set_entty() -> bool {
    std::env::var("DPKG_COLORS").unwrap_or_else(|_| "auto".into()) == "auto"
        && !std::io::stdout().is_terminal()
}

// ---------------------------------------------------------------------
// Dpkg::IPC — process execution
// ---------------------------------------------------------------------

fn printcmd(args: &[String]) {
    note_diag();
    dp::printcmd(args);
}

/// perl `system @args`: LIST form execs directly; a single scalar goes
/// through the shell-metachar test (`sh -c`) or `split ' '`. On exec
/// failure perl warns `Can't exec "prog": $!` at the system() call
/// site line, then returns -1.
fn perl_system_at(args: &[String], warn_line: u32) -> WaitStatus {
    let argv: Vec<String> = if args.len() == 1 {
        let s = args[0].as_str();
        if s.is_empty() {
            Vec::new()
        } else if s.bytes().any(is_shell_meta) {
            vec!["sh".to_string(), "-c".to_string(), s.to_string()]
        } else {
            s.split(' ')
                .filter(|f| !f.is_empty())
                .map(|f| f.to_string())
                .collect()
        }
    } else {
        args.to_vec()
    };
    if argv.is_empty() {
        dp::set_errno(&std::io::Error::from_raw_os_error(2));
        return WaitStatus::Failed;
    }
    match Command::new(&argv[0]).args(&argv[1..]).status() {
        Ok(st) => {
            let w = from_exit(st);
            set_wait(w);
            w
        }
        Err(e) => {
            dp::set_errno(&e);
            set_wait(WaitStatus::Failed);
            // pp_system's "Can't exec" warning — reports the line of
            // the system() call in the script.
            let eno = dp::errno_string();
            dp::perl_warn(
                &format!("Can't exec \"{}\": {}", argv[0], eno),
                &opts_prog0(),
                warn_line,
            );
            WaitStatus::Failed
        }
    }
}

fn perl_system(args: &[String]) -> WaitStatus {
    perl_system_at(args, 913)
}

fn opts_prog0() -> String {
    PROG0.with(|p| p.borrow().clone())
}

/// Empirically verified perl exec single-scalar metachar set.
fn is_shell_meta(b: u8) -> bool {
    matches!(
        b,
        b'?' | b'~'
            | b'{'
            | b'}'
            | b'['
            | b']'
            | b'*'
            | b'\\'
            | b'$'
            | b'&'
            | b'|'
            | b';'
            | b'<'
            | b'>'
            | b'('
            | b')'
            | b'`'
            | b'"'
            | b'\''
            | b'='
            | b'\n'
    )
}

/// `subprocerr($cmdline)` — die with the $? status description.
fn subprocerr(cmdline: &str) -> ! {
    note_diag();
    match wait_status() {
        WaitStatus::Exited(c) => errorf(
            "%s subprocess returned exit status %d",
            &[cmdline, &c.to_string()],
        ),
        WaitStatus::Signaled(s) => errorf(
            "%s subprocess was killed by signal %d",
            &[cmdline, &s.to_string()],
        ),
        WaitStatus::Failed => errorf(
            "%s subprocess failed with unknown status code %d",
            &[cmdline, "-1"],
        ),
    }
}

/// `run_cmd(@cmd)` — printcmd + system, subprocerr on failure.
fn run_cmd(args: &[String]) {
    printcmd(args);
    if !perl_system(args).is_success() {
        subprocerr(&args.join(" "));
    }
}

/// `Dpkg::Path::find_command`.
pub fn find_command(cmd: &str) -> Option<String> {
    if cmd.is_empty() {
        return None;
    }
    if cmd.contains('/') {
        return is_executable(cmd).then(|| cmd.to_string());
    }
    let path = std::env::var("PATH").unwrap_or_default();
    for dir in path.split(':') {
        let cand = format!("{dir}/{cmd}");
        if is_executable(&cand) {
            return Some(cand);
        }
    }
    None
}

fn is_executable(p: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match fs::metadata(p) {
        Ok(m) => m.is_file() && m.permissions().mode() & 0o111 != 0,
        Err(e) => {
            dp::set_errno(&e);
            false
        }
    }
}

// ---------------------------------------------------------------------
// Dpkg::BuildTypes
// ---------------------------------------------------------------------

fn build_type() -> u32 {
    BUILD_TYPE.load(Ordering::Relaxed)
}
fn build_has_any(bits: u32) -> bool {
    build_type() & bits != 0
}
fn build_has_all(bits: u32) -> bool {
    build_type() & bits == bits
}
fn build_has_none(bits: u32) -> bool {
    !build_has_any(bits)
}
fn build_is(bits: u32) -> bool {
    build_type() == bits
}

pub fn set_build_type(t: u32, option: &str) {
    let cur = build_type();
    if build_has_none(BUILD_DEFAULT) && cur != t {
        if let Some(prev) = BUILD_OPTION.lock().unwrap().clone() {
            usageerr(&format!("cannot combine {prev} and {option}"));
        }
    }
    BUILD_TYPE.store(t, Ordering::Relaxed);
    *BUILD_OPTION.lock().unwrap() = Some(option.to_string());
}

/// perl `split /,/, $s` — empty string → (); trailing empty fields
/// dropped, interior empties kept.
pub fn perl_split_comma(s: &str) -> Vec<String> {
    let mut v: Vec<String> = s.split(',').map(|x| x.to_string()).collect();
    while v.last().is_some_and(|x| x.is_empty()) {
        v.pop();
    }
    v
}

pub fn set_build_type_from_options(parts: &str, option: &str) {
    let mut t = 0u32;
    for ty in perl_split_comma(parts) {
        let bits = match ty.as_str() {
            "full" => BUILD_FULL,
            "source" => BUILD_SOURCE,
            "binary" => BUILD_BINARY,
            "any" => BUILD_ARCH_DEP,
            "all" => BUILD_ARCH_INDEP,
            _ => usageerr(&format!("unknown build type {ty}")),
        };
        t |= bits;
    }
    set_build_type(t, option);
}

/// set_build_type_from_targets — nocheck => 1.
pub fn set_build_type_from_targets(targets: &str, option: &str) {
    let mut t = 0u32;
    for target in perl_split_comma(targets) {
        t |= match target.as_str() {
            "clean" => BUILD_SOURCE,
            "build" => BUILD_BINARY,
            "build-arch" => BUILD_ARCH_DEP,
            "build-indep" => BUILD_ARCH_INDEP,
            "binary" => BUILD_BINARY,
            "binary-arch" => BUILD_ARCH_DEP,
            "binary-indep" => BUILD_ARCH_INDEP,
            _ => BUILD_BINARY,
        };
    }
    BUILD_TYPE.store(t, Ordering::Relaxed);
    *BUILD_OPTION.lock().unwrap() = Some(option.to_string());
}

fn get_build_options_from_type() -> String {
    let mut local = build_type();
    let mut parts = Vec::new();
    for (name, bits) in [
        ("full", BUILD_FULL),
        ("source", BUILD_SOURCE),
        ("binary", BUILD_BINARY),
        ("any", BUILD_ARCH_DEP),
        ("all", BUILD_ARCH_INDEP),
    ] {
        if local & bits == bits {
            parts.push(name);
            local &= !bits;
        }
    }
    parts.join(",")
}

// ---------------------------------------------------------------------
// Dpkg::BuildOptions
// ---------------------------------------------------------------------

/// `Dpkg::BuildOptions->new()` — merges DEB_BUILD_OPTIONS.
#[derive(Default)]
pub struct BuildOptions {
    options: BTreeMap<String, Option<String>>,
}

impl BuildOptions {
    pub fn new() -> Self {
        let mut o = BuildOptions {
            options: BTreeMap::new(),
        };
        if let Ok(v) = std::env::var("DEB_BUILD_OPTIONS") {
            o.merge(&v, "DEB_BUILD_OPTIONS");
        }
        o
    }

    pub fn merge(&mut self, content: &str, source: &str) -> usize {
        let mut count = 0;
        for tok in content.split_whitespace() {
            let Some((key, value)) = parse_opt_token(tok) else {
                warningf("invalid flag in %s: %s", &[source, tok]);
                continue;
            };
            if self.set(&key, value.as_deref()) {
                count += 1;
            }
        }
        count
    }

    pub fn set(&mut self, key: &str, value: Option<&str>) -> bool {
        let mut value = value.map(|s| s.to_string());
        if matches!(key, "terse" | "noopt" | "nostrip" | "nocheck") && value.is_some() {
            value = None;
        } else if key == "parallel" {
            if value.is_none() {
                value = Some(String::new());
            }
            if !value
                .as_deref()
                .unwrap()
                .chars()
                .all(|c| c.is_ascii_digit())
            {
                return false;
            }
        }
        self.options.insert(key.to_string(), value);
        true
    }

    pub fn has(&self, key: &str) -> bool {
        self.options.contains_key(key)
    }

    /// `output()` — sorted "k=v"/"k" space-joined.
    fn output(&self) -> String {
        self.options
            .iter()
            .map(|(k, v)| match v {
                Some(val) => format!("{k}={val}"),
                None => k.clone(),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// `export()` — DEB_BUILD_OPTIONS = output().
    pub fn export(&self) {
        dp_env_set("DEB_BUILD_OPTIONS", &self.output());
    }
}

/// `^([a-z][a-z0-9_-]*)(?:=(\S*))?$`
fn parse_opt_token(tok: &str) -> Option<(String, Option<String>)> {
    let b = tok.as_bytes();
    if b.is_empty() || !b[0].is_ascii_lowercase() {
        return None;
    }
    let mut i = 1;
    while i < b.len()
        && (b[i].is_ascii_lowercase() || b[i].is_ascii_digit() || b[i] == b'_' || b[i] == b'-')
    {
        i += 1;
    }
    if i == b.len() {
        return Some((tok.to_string(), None));
    }
    if b[i] != b'=' {
        return None;
    }
    let val = &tok[i + 1..];
    // \S* — no whitespace allowed
    if val.bytes().any(|c| c.is_ascii_whitespace()) {
        return None;
    }
    Some((tok[..i].to_string(), Some(val.to_string())))
}

// ---------------------------------------------------------------------
// environment helpers
// ---------------------------------------------------------------------

fn dp_env_set(k: &str, v: &str) {
    std::env::set_var(k, v);
}

fn dp_env_set_opt(k: &str, v: Option<&str>) {
    match v {
        Some(s) => std::env::set_var(k, s),
        None => std::env::remove_var(k),
    }
}

// ---------------------------------------------------------------------
// Dpkg::Conf
// ---------------------------------------------------------------------

const CONFDIR: &str = "/etc/dpkg";

/// `load_config('buildpackage.conf')` → option strings for @ARGV.
pub fn load_buildpackage_conf() -> Vec<String> {
    let mut opts = Vec::new();
    let sys = format!("{CONFDIR}/buildpackage.conf");
    if Path::new(&sys).exists() {
        conf_parse_file(&sys, &mut opts);
    }
    let confdir = std::env::var("XDG_CONFIG_HOME").ok().or_else(|| {
        std::env::var("HOME")
            .ok()
            .filter(|h| !h.is_empty())
            .map(|h| format!("{h}/.config"))
    });
    if let Some(d) = confdir {
        if !d.is_empty() {
            let user = format!("{d}/dpkg/buildpackage.conf");
            if Path::new(&user).exists() {
                conf_parse_file(&user, &mut opts);
            }
        }
    }
    opts
}

/// `Dpkg::Conf::parse` — allow_short=0.
fn conf_parse_file(path: &str, out: &mut Vec<String>) {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            dp::set_errno(&e);
            syserr(&format!("cannot read {path}"));
        }
    };
    for (lineno, raw) in text.lines().enumerate() {
        let lineno = lineno + 1;
        let mut line = raw.trim().to_string();
        // s/\s+=\s+/=/ — first occurrence only
        if let Some(p) = find_pat(&line, " = ") {
            line.replace_range(p..p + 3, "=");
        }
        // s/\s+/=/ unless m/=/ — first whitespace run
        if !line.contains('=') {
            if let Some(p) = line.find(char::is_whitespace) {
                let bytes = line.as_bytes();
                let mut e = p;
                while e < bytes.len() && (bytes[e] as char).is_whitespace() {
                    e += 1;
                }
                line.replace_range(p..e, "=");
            }
        }
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let b = line.as_bytes();
        if b.len() >= 2 && b[0] == b'-' && b[1] != b'-' {
            warningf(
                "short option not allowed in %s, line %d",
                &[path, &lineno.to_string()],
            );
            continue;
        }
        if let Some(eq) = line.find('=') {
            let name = &line[..eq];
            let mut value = line[eq + 1..].to_string();
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_graphic() && c != '=') {
                warningf(
                    "invalid syntax for option in %s, line %d",
                    &[path, &lineno.to_string()],
                );
                continue;
            }
            let paired = value.len() >= 2
                && ((value.starts_with('"') && value.ends_with('"'))
                    || (value.starts_with('\'') && value.ends_with('\'')));
            if paired {
                value = value[1..value.len() - 1].to_string();
            }
            let name = if name.starts_with('-') {
                name.to_string()
            } else {
                format!("--{name}")
            };
            out.push(format!("{name}={value}"));
        } else {
            if line.chars().any(char::is_whitespace) {
                warningf(
                    "invalid syntax for option in %s, line %d",
                    &[path, &lineno.to_string()],
                );
                continue;
            }
            let name = if line.starts_with('-') {
                line.clone()
            } else {
                format!("--{line}")
            };
            out.push(name);
        }
    }
}

fn find_pat(hay: &str, pat: &str) -> Option<usize> {
    hay.find(pat)
}

// ---------------------------------------------------------------------
// vendor resolution + hooks (Dpkg::Vendor)
// ---------------------------------------------------------------------

const ORIGINS_DIR: &str = "/etc/dpkg/origins";

fn ucfirst(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// `get_vendor_file($vendor)` — candidate filename variants.
fn vendor_file(vendor: &str) -> Option<String> {
    // $vendor_sep = s{[^A-Za-z0-9]}{-}gr — single-char substitution.
    let sep1: String = vendor
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let mut names: Vec<String> = Vec::new();
    let push = |n: String, names: &mut Vec<String>| {
        if !names.contains(&n) {
            names.push(n);
        }
    };
    let lcs = sep1.to_lowercase();
    let ucs = ucfirst(&sep1);
    let ucls = ucfirst(&lcs);
    push(lcs.clone(), &mut names);
    push(sep1.clone(), &mut names);
    push(ucls, &mut names);
    push(ucs, &mut names);
    // obsolete (non-remapped) variants
    let lv = vendor.to_lowercase();
    let uv = ucfirst(vendor);
    let ulv = ucfirst(&lv);
    push(lv, &mut names);
    push(vendor.to_string(), &mut names);
    push(ulv, &mut names);
    push(uv, &mut names);
    // spaces → '-' variant
    if vendor.chars().any(char::is_whitespace) {
        let sp: String = vendor
            .chars()
            .map(|c| if c.is_whitespace() { '-' } else { c })
            .collect();
        let sl = sp.to_lowercase();
        let su = ucfirst(&sp);
        let sul = ucfirst(&sl);
        push(sl, &mut names);
        push(sp.clone(), &mut names);
        push(sul, &mut names);
        push(su, &mut names);
    }
    for n in names {
        let p = format!("{ORIGINS_DIR}/{n}");
        if Path::new(&p).exists() {
            return Some(p);
        }
    }
    None
}

/// origins file → (Vendor, Parent).
fn origins_fields(path: &str) -> Option<(Option<String>, Option<String>)> {
    let text = fs::read_to_string(path).ok()?;
    let stanzas = parse_stanzas(&text);
    let f = stanzas.into_iter().next()?;
    Some((
        f.get("Vendor").map(|s| s.to_string()),
        f.get("Parent").map(|s| s.to_string()),
    ))
}

fn vendor_info(name: &str) -> Option<(Option<String>, Option<String>)> {
    let f = vendor_file(name)?;
    origins_fields(&f)
}

/// `get_current_vendor()` — DEB_VENDOR origins Vendor, else default.
fn current_vendor() -> Option<String> {
    if std::env::var_os("DEB_VENDOR").is_some() {
        let v = std::env::var("DEB_VENDOR").unwrap_or_default();
        if let Some((Some(vendor), _)) = vendor_info(&v) {
            return Some(vendor);
        }
    }
    vendor_info("default").and_then(|(v, _)| v)
}

/// `get_vendor_object` — resolve to vendor family:
/// "ubuntu" | "debian" | "devuan" | "default".
fn vendor_family() -> &'static str {
    let vendor = current_vendor().unwrap_or_else(|| "Default".to_string());
    vendor_resolve(&vendor, 0)
}

fn vendor_resolve(name: &str, depth: u32) -> &'static str {
    if depth > 8 {
        return "default";
    }
    // module name: split on non-alnum, ucfirst each part, join
    let module: String = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|p| !p.is_empty())
        .map(|p| ucfirst(&p.to_lowercase()))
        .collect();
    match module.as_str() {
        "Debian" => return "debian",
        "Ubuntu" => return "ubuntu",
        "Devuan" => return "devuan",
        "Default" => return "default",
        _ => {}
    }
    if let Some((_, Some(p))) = vendor_info(name) {
        if perl_true(&p) {
            return vendor_resolve(&p, depth + 1);
        }
    }
    "default"
}

pub fn vendor_update_buildopts(build_opts: &mut BuildOptions) {
    // Ubuntu only: riscv64 → nocheck=1.
    if vendor_family() == "ubuntu" && sigmaos_dpkg_architecture::get_host_arch() == "riscv64" {
        build_opts.set("nocheck", None);
    }
}

fn vendor_update_buildprofiles(profiles: &mut Vec<String>) {
    if vendor_family() != "ubuntu" {
        return;
    }
    if !profiles.iter().any(|p| p == "noudeb" || p == "!noudeb") {
        profiles.insert(0, "noudeb".to_string());
    } else {
        profiles.retain(|p| p != "!noudeb");
    }
}

fn vendor_sanitize_environment() {
    // Debian.pm (Ubuntu/Devuan via SUPER) — Default does nothing.
    match vendor_family() {
        "debian" | "ubuntu" | "devuan" => {
            dp_env_set("LC_COLLATE", "C.UTF-8");
            // umask 0022 — Debian.pm 'sanitize-environment' hook.
            #[cfg(unix)]
            {
                let _ = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o022));
            }
        }
        _ => {}
    }
}

fn vendor_launchpad_bugs_fixed() -> bool {
    vendor_family() == "ubuntu"
}

// ---------------------------------------------------------------------
// Dpkg::BuildProfiles::set_build_profiles
// ---------------------------------------------------------------------

/// perl `split ' ', $s` — awk-style: strips ends, collapses runs.
fn perl_split_space(s: &str) -> Vec<String> {
    s.split_whitespace().map(|x| x.to_string()).collect()
}

fn set_build_profiles(cli_profiles: &[String]) {
    // if (!@profiles && BuildEnv::has(env)) @profiles = split ' ', get
    let mut profiles: Vec<String> = if cli_profiles.is_empty() {
        if std::env::var_os("DEB_BUILD_PROFILES").is_some() {
            perl_split_space(&std::env::var("DEB_BUILD_PROFILES").unwrap_or_default())
        } else {
            Vec::new()
        }
    } else {
        cli_profiles.to_vec()
    };
    vendor_update_buildprofiles(&mut profiles);
    dp_env_set("DEB_BUILD_PROFILES", &profiles.join(" "));
}

// ---------------------------------------------------------------------
// Dpkg::Version
// ---------------------------------------------------------------------

// version_check needs the no_revision flag — restructure:
/// `version_check($v)` — exact perl messages.
fn version_check(v: &DpkgVersionFull) -> Result<(), String> {
    if v.raw.is_empty() {
        return Err("version number cannot be empty".into());
    }
    if v.epoch.is_empty() {
        return Err("epoch part of the version number cannot be empty".into());
    }
    if v.version.is_empty() {
        return Err("upstream version cannot be empty".into());
    }
    if v.revision_empty {
        return Err("revision cannot be empty".into());
    }
    if v.version
        .chars()
        .next()
        .is_some_and(|c| !c.is_ascii_digit())
    {
        return Err("version number does not start with digit".into());
    }
    if let Some(c) = v
        .raw
        .chars()
        .find(|&c| !matches!(c, '-' | '+' | ':' | '.' | '0'..='9' | 'a'..='z' | 'A'..='Z' | '~'))
    {
        return Err(format!("version number contains illegal character '{c}'"));
    }
    if !v.epoch.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!(
            "epoch part of the version number is not a number: '{}'",
            v.epoch
        ));
    }
    Ok(())
}

struct DpkgVersionFull {
    epoch: String,
    version: String,
    revision: String,
    revision_empty: bool, // revision == '' (present but empty)
    no_revision: bool,    // no '-' in input
    raw: String,
}

impl DpkgVersionFull {
    fn new(s: &str) -> Self {
        let (epoch, rest) = match s.split_once(':') {
            Some((e, r)) => (e.to_string(), r.to_string()),
            None => ("0".to_string(), s.to_string()),
        };
        let (version, revision, no_revision) = match rest.rfind('-') {
            Some(p) => (rest[..p].to_string(), rest[p + 1..].to_string(), false),
            None => (rest.clone(), "0".to_string(), true),
        };
        let revision_empty = !no_revision && revision.is_empty();
        Self {
            epoch,
            version,
            revision,
            revision_empty,
            no_revision,
            raw: s.to_string(),
        }
    }

    /// as_string(omit_epoch => 1) — epoch+':' dropped; revision kept
    /// unless input had none.
    fn as_string_no_epoch(&self) -> String {
        let mut s = self.version.clone();
        if !self.no_revision {
            s.push('-');
            s.push_str(&self.revision);
        }
        s
    }

    fn upstream(&self) -> &str {
        &self.version
    }
}

// ---------------------------------------------------------------------
// Dpkg::OpenPGP (backend detection, can_use_secrets, inline_sign)
// ---------------------------------------------------------------------

const OPENPGP_OK: i32 = 0;
const OPENPGP_MISSING_CMD: i32 = -1;
const OPENPGP_NEEDS_KEYSTORE: i32 = -2;
const OPENPGP_CMD_CANNOT_SIGN: i32 = -3;
const OPENPGP_KEY_CANNOT_SIGN: i32 = 79;

fn openpgp_error_string(status: i32) -> &'static str {
    match status {
        0 => "success",
        3 => "no acceptable signature found",
        19 => "missing required argument",
        37 => "unsupported option",
        41 => "invalid data type",
        53 => "non-text input where text expected",
        59 => "output file already exists",
        61 => "input file does not exist",
        67 => "cannot unlock password-protected key",
        69 => "unsupported subcommand",
        79 => "key is not signature-capable",
        -1 => "missing OpenPGP implementation",
        -2 => "specified key needs a keystore",
        -3 => "OpenPGP backend command cannot sign",
        _ => "unknown OpenPGP error",
    }
}

struct KeyHandle {
    typ: String,
    handle: String,
}

impl KeyHandle {
    /// `Dpkg::OpenPGP::KeyHandle->new(type => ..., handle => ...)`.
    fn new(typ: &str, handle: &str) -> Self {
        let mut k = KeyHandle {
            typ: typ.to_string(),
            handle: handle.to_string(),
        };
        k.sanitize();
        k
    }

    /// `_sanitize` — 'auto' resolves; 'autoid' → keyid|userid.
    fn sanitize(&mut self) {
        let mut ty = self.typ.clone();
        if ty == "auto" {
            ty = if Path::new(&self.handle).exists() {
                "keyfile".into()
            } else {
                "autoid".into()
            };
        }
        if ty == "autoid" {
            let h = self.handle.strip_prefix("0x").unwrap_or(&self.handle);
            if !h.is_empty() && h.chars().all(|c| c.is_ascii_hexdigit()) {
                self.handle = h.to_string();
                ty = "keyid".into();
            } else {
                ty = "userid".into();
            }
        } else if ty == "keyid" {
            let h = self.handle.strip_prefix("0x").unwrap_or(&self.handle);
            if !h.is_empty() && h.chars().all(|c| c.is_ascii_hexdigit()) {
                self.handle = h.to_string();
            }
        }
        self.typ = ty;
    }

    fn needs_keystore(&self) -> bool {
        self.typ == "keyid" || self.typ == "userid"
    }
}

#[derive(Clone, Copy, PartialEq)]
enum BackendKind {
    GnuPG,
    Sequoia,
    Sop,
    Dummy,
}

struct OpenPGP {
    backend: BackendKind,
    cmd: Option<String>,
    cmdstore: Option<String>,
    #[allow(dead_code)]
    cmdv: Option<String>,
}

impl OpenPGP {
    /// `Dpkg::OpenPGP->new(backend, cmd, needs => {keystore})`.
    fn new(backend_opt: Option<&str>, cmd_opt: Option<&str>, needs_keystore: bool) -> Self {
        // _detect_cmd: 'auto'/undef → first default found on PATH;
        // explicit → find_command (undef if not executable).
        let detect = |cmd: Option<&str>, defaults: &[&str]| -> Option<String> {
            match cmd {
                None | Some("auto") => defaults.iter().find_map(|d| find_command(d)),
                Some(c) => find_command(c),
            }
        };
        // cmdv/cmdstore always 'auto' here (perl passes only cmd/cmdv
        // defaults; buildpackage sets cmd only).
        let candidate =
            |kind: BackendKind, cv: &[&str], cs: &[&str], c: &[&str]| -> Option<OpenPGP> {
                let o = OpenPGP {
                    backend: kind,
                    cmdv: detect(None, cv),
                    cmdstore: detect(None, cs),
                    cmd: detect(cmd_opt, c),
                };
                // _auto_backend filters: has_backend_cmd (+keystore need).
                let has_cmd = match kind {
                    BackendKind::GnuPG => o.cmd.is_some() && o.cmdstore.is_some(),
                    BackendKind::Dummy => false,
                    _ => o.cmd.is_some(),
                };
                if !has_cmd {
                    return None;
                }
                if needs_keystore {
                    let has_ks = match kind {
                        BackendKind::GnuPG => gpg_has_keystore(),
                        _ => false,
                    };
                    if !has_ks {
                        return None;
                    }
                }
                Some(o)
            };
        let chosen = match backend_opt.unwrap_or("auto") {
            "auto" => [
                candidate(BackendKind::Sop, &[], &[], &["sqop", "pgpainless-cli"]),
                candidate(BackendKind::Sequoia, &[], &[], &["sq"]),
                candidate(
                    BackendKind::GnuPG,
                    &["gpgv-sq", "gpgv"],
                    &["gpg-agent"],
                    &["gpg-sq", "gpg"],
                ),
            ]
            .into_iter()
            .flatten()
            .next(),
            "sop" => candidate(BackendKind::Sop, &[], &[], &["sqop", "pgpainless-cli"]),
            "sq" => candidate(BackendKind::Sequoia, &[], &[], &["sq"]),
            "gpg" => candidate(
                BackendKind::GnuPG,
                &["gpgv-sq", "gpgv"],
                &["gpg-agent"],
                &["gpg-sq", "gpg"],
            ),
            other => errorf("unknown OpenPGP backend %s", &[other]),
        };
        chosen.unwrap_or(OpenPGP {
            backend: BackendKind::Dummy,
            cmd: None,
            cmdstore: None,
            cmdv: None,
        })
    }

    /// Explicit-backend path: perl loads the named backend WITHOUT the
    /// auto filters, erroring only if the module is missing (never).
    fn load_explicit(backend: &str, cmd_opt: Option<&str>) -> Self {
        let detect = |cmd: Option<&str>, defaults: &[&str]| -> Option<String> {
            match cmd {
                None | Some("auto") => defaults.iter().find_map(|d| find_command(d)),
                Some(c) => find_command(c),
            }
        };
        let (kind, cv, cs, c): (BackendKind, &[&str], &[&str], &[&str]) = match backend {
            "sop" => (BackendKind::Sop, &[], &[], &["sqop", "pgpainless-cli"]),
            "sq" => (BackendKind::Sequoia, &[], &[], &["sq"]),
            "gpg" => (
                BackendKind::GnuPG,
                &["gpgv-sq", "gpgv"],
                &["gpg-agent"],
                &["gpg-sq", "gpg"],
            ),
            _ => errorf("unknown OpenPGP backend %s", &[backend]),
        };
        OpenPGP {
            backend: kind,
            cmdv: detect(None, cv),
            cmdstore: detect(None, cs),
            cmd: detect(cmd_opt, c),
        }
    }

    fn has_backend_cmd(&self) -> bool {
        match self.backend {
            BackendKind::GnuPG => self.cmd.is_some() && self.cmdstore.is_some(),
            BackendKind::Dummy => false,
            _ => self.cmd.is_some(),
        }
    }

    /// `can_use_secrets($key)`.
    fn can_use_secrets(&self, key: &KeyHandle) -> bool {
        if !self.has_backend_cmd() {
            return false;
        }
        if key.typ == "keyfile" && !Path::new(&key.handle).is_file() {
            return false;
        }
        if key.typ == "keystore" && !Path::new(&key.handle).exists() {
            return false;
        }
        match self.backend {
            BackendKind::GnuPG => gpg_has_keystore(),
            _ => !key.needs_keystore(),
        }
    }

    /// `inline_sign($data, $inlinesigned, $key)`.
    fn inline_sign(&self, data: &str, inlinesigned: &str, key: &mut KeyHandle) -> i32 {
        match self.backend {
            BackendKind::Dummy => OPENPGP_MISSING_CMD,
            BackendKind::Sop => {
                if key.needs_keystore() {
                    return OPENPGP_NEEDS_KEYSTORE;
                }
                let rc = sop_exec(
                    self.cmd.as_deref().unwrap_or(""),
                    &[
                        "inline-sign".to_string(),
                        "--as".to_string(),
                        "clearsigned".to_string(),
                        "--".to_string(),
                        key.handle.clone(),
                    ],
                    data,
                    inlinesigned,
                );
                if rc != 0 {
                    OPENPGP_CMD_CANNOT_SIGN
                } else {
                    OPENPGP_OK
                }
            }
            BackendKind::Sequoia => {
                if self.cmd.is_none() {
                    return OPENPGP_MISSING_CMD;
                }
                if key.needs_keystore() {
                    return OPENPGP_NEEDS_KEYSTORE;
                }
                let rc = sq_exec(
                    self.cmd.as_deref().unwrap_or(""),
                    &[
                        "sign".to_string(),
                        "--cleartext-signature".to_string(),
                        "--signer-file".to_string(),
                        key.handle.clone(),
                        "--output".to_string(),
                        inlinesigned.to_string(),
                        data.to_string(),
                    ],
                );
                if rc != 0 {
                    OPENPGP_KEY_CANNOT_SIGN
                } else {
                    OPENPGP_OK
                }
            }
            BackendKind::GnuPG => self.gpg_inline_sign(data, inlinesigned, key),
        }
    }

    fn gpg_inline_sign(&self, data: &str, inlinesigned: &str, key: &mut KeyHandle) -> i32 {
        if !(self.cmd.is_some() && self.cmdstore.is_some()) {
            return OPENPGP_MISSING_CMD;
        }
        let cmd = self.cmd.clone().unwrap();
        let mut exec: Vec<String> = vec![cmd];
        exec.extend(["--weak-digest", "SHA1", "--weak-digest", "RIPEMD160"].map(String::from));
        exec.extend(
            [
                "--utf8-strings",
                "--textmode",
                "--armor",
                "--openpgp",
                "--personal-digest-preferences",
                "SHA512 SHA384 SHA256 SHA224",
            ]
            .map(String::from),
        );
        let mut gpg_home_tmp: Option<String> = None;
        if key.typ == "keyfile" {
            // promote keyfile → keystore via tempdir + --import
            let gpg_home = tempdir_mktemp("dpkg-sign");
            gpg_home_tmp = Some(gpg_home.clone());
            let mut imp = exec.clone();
            imp.push("--homedir".into());
            imp.push(gpg_home.clone());
            imp.extend(["--quiet", "--no-tty", "--batch", "--import"].map(String::from));
            imp.push(key.handle.clone());
            let _ = gpg_exec(&imp);
            key.typ = "keystore".into();
            key.handle = gpg_home;
        }
        if key.typ == "keystore" {
            exec.push("--homedir".into());
            exec.push(key.handle.clone());
        } else {
            exec.push("--local-user".into());
            exec.push(key.handle.clone());
        }
        exec.push("--output".into());
        exec.push(inlinesigned.to_string());
        exec.push("--clearsign".into());
        exec.push(data.to_string());
        let rc = gpg_exec(&exec);
        if let Some(h) = gpg_home_tmp {
            remove_dir_all(&h);
        }
        if rc != 0 {
            OPENPGP_CMD_CANNOT_SIGN
        } else {
            OPENPGP_OK
        }
    }
}

fn gpg_has_keystore() -> bool {
    if let Ok(h) = std::env::var("GNUPGHOME") {
        if !h.is_empty() && Path::new(&h).exists() {
            return true;
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() && Path::new(&format!("{home}/.gnupg")).exists() {
            return true;
        }
    }
    false
}

/// `File::Temp->newdir('prefix.XXXXXXXX', TMPDIR=>1)` — /tmp-based.
fn tempdir_mktemp(prefix: &str) -> String {
    let base = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into());
    mktemp_in(&base, prefix)
}

/// `tempdir('prefix.XXXXXXXX', CLEANUP=>1)` — no TMPDIR option:
/// with empty/unset $TMPDIR perl uses a cwd-relative path.
fn tempdir_clean(prefix: &str) -> String {
    let base = std::env::var("TMPDIR").unwrap_or_default();
    if base.is_empty() {
        // cwd-relative — perl returns "prefix.XXX" with no "./".
        for i in 0..10000u64 {
            let n = format!("{:08x}", (i.wrapping_mul(2654435761) >> 8) & 0xffffffff);
            let p = format!("{prefix}.{n}");
            if !Path::new(&p).exists() && fs::create_dir(&p).is_ok() {
                return p;
            }
        }
        let p = format!("{prefix}.xxxxxxxx");
        let _ = fs::create_dir(&p);
        return p;
    }
    mktemp_in(&base, prefix)
}

fn mktemp_in(base: &str, prefix: &str) -> String {
    for i in 0..10000u64 {
        let n = format!("{:08x}", (i.wrapping_mul(2654435761) >> 8) & 0xffffffff);
        let p = format!("{base}/{prefix}.{n}");
        if !Path::new(&p).exists() && fs::create_dir(&p).is_ok() {
            return p;
        }
    }
    let p = format!("{base}/{prefix}.xxxxxxxx");
    let _ = fs::create_dir(&p);
    p
}

fn remove_dir_all(p: &str) {
    let _ = fs::remove_dir_all(p);
}

/// `_gpg_exec` — spawn with captured stdout/stderr, 10s timeout.
fn gpg_exec(exec: &[String]) -> i32 {
    gpg_exec_timeout(exec, 10)
}

fn gpg_exec_timeout(exec: &[String], timeout_secs: u64) -> i32 {
    let mut child = match Command::new(&exec[0])
        .args(&exec[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            // spawn() child-side: syserr("unable to execute ...") then
            // die → exit ENOTTY(25) on non-tty else errno.
            let errno = e.raw_os_error().unwrap_or(0);
            note_diag();
            eprintln!(
                "{}: error: unable to execute {}: {}",
                dp::progname(),
                exec.join(" "),
                errno_str(errno)
            );
            let code = die_errno(errno);
            set_wait(WaitStatus::Exited(code));
            return code;
        }
    };
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let h_out = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = out.read_to_end(&mut v);
        v
    });
    let h_err = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = err.read_to_end(&mut v);
        v
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if std::time::Instant::now() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            Err(_) => break None,
        }
    };
    let stdout = h_out.join().unwrap_or_default();
    let stderr = h_err.join().unwrap_or_default();
    match status {
        Some(st) => {
            let w = from_exit(st);
            set_wait(w);
            match w {
                WaitStatus::Exited(c) => {
                    if c != 0 {
                        eprint!(
                            "{}{}",
                            String::from_utf8_lossy(&stdout),
                            String::from_utf8_lossy(&stderr)
                        );
                        note_diag();
                    }
                    c
                }
                _ => subprocerr(&exec.join(" ")),
            }
        }
        None => errorf(
            "child process didn't complete in %d seconds",
            &[&timeout_secs.to_string()],
        ),
    }
}

fn die_errno(errno: i32) -> i32 {
    let mode = std::env::var("DPKG_COLORS").unwrap_or_else(|_| "auto".into());
    if mode == "auto" && !std::io::stdout().is_terminal() && !std::io::stderr().is_terminal() {
        25
    } else {
        errno.max(1)
    }
}

fn errno_str(errno: i32) -> String {
    match errno {
        1 => "Operation not permitted".into(),
        2 => "No such file or directory".into(),
        6 => "No such device or address".into(),
        13 => "Permission denied".into(),
        20 => "Not a directory".into(),
        21 => "Is a directory".into(),
        24 => "Too many open files".into(),
        25 => "Inappropriate ioctl for device".into(),
        26 => "Text file busy".into(),
        27 => "File too large".into(),
        28 => "No space left on device".into(),
        _ => format!("Unknown error {errno}"),
    }
}

/// `_sop_exec` — sqop/pgpainless-cli.
fn sop_exec(cmd: &str, args: &[String], input: &str, output: &str) -> i32 {
    let mut c = Command::new(cmd);
    c.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::from(create_file(output)))
        .stderr(Stdio::piped());
    match c.spawn() {
        Ok(mut child) => {
            if let Some(mut si) = child.stdin.take() {
                let _ = si.write_all(input.as_bytes());
            }
            let st = child.wait().map(from_exit).unwrap_or(WaitStatus::Failed);
            set_wait(st);
            match st {
                WaitStatus::Exited(c) => c,
                _ => subprocerr(&format!("{cmd} {}", args.join(" "))),
            }
        }
        Err(_) => OPENPGP_MISSING_CMD,
    }
}

fn create_file(path: &str) -> fs::File {
    fs::File::create(path).unwrap_or_else(|_| fs::File::open("/dev/null").unwrap())
}

/// `_sq_exec` — sq sign (captures output like perl).
fn sq_exec(cmd: &str, args: &[String]) -> i32 {
    match Command::new(cmd).args(args).output() {
        Ok(o) => {
            let st = from_exit(o.status);
            set_wait(st);
            match st {
                WaitStatus::Exited(c) => {
                    if c != 0 {
                        eprint!(
                            "{}{}",
                            String::from_utf8_lossy(&o.stdout),
                            String::from_utf8_lossy(&o.stderr)
                        );
                        note_diag();
                    }
                    c
                }
                _ => subprocerr(&format!("{cmd} {}", args.join(" "))),
            }
        }
        Err(_) => 1,
    }
}

// ---------------------------------------------------------------------
// Dpkg::Control — typed load/save for .changes/.buildinfo
// ---------------------------------------------------------------------

const CTRL_FILE_CHANGES: u32 = 1 << 6;
const CTRL_FILE_BUILDINFO: u32 = 1 << 15;

const CHANGES_ORDER_BASE: &[&str] = &[
    "Format",
    "Date",
    "Source",
    "Binary",
    "Binary-Only",
    "Built-For-Profiles",
    "Architecture",
    "Version",
    "Distribution",
    "Urgency",
    "Maintainer",
    "Changed-By",
    "Description",
    "Closes",
    "Changes",
    "Checksums-Md5",
    "Checksums-Sha1",
    "Checksums-Sha256",
    "Files",
];

const BUILDDINFO_ORDER: &[&str] = &[
    "Format",
    "Source",
    "Binary",
    "Architecture",
    "Version",
    "Binary-Only-Changes",
    "Checksums-Md5",
    "Checksums-Sha1",
    "Checksums-Sha256",
    "Build-Origin",
    "Build-Architecture",
    "Build-Kernel-Version",
    "Build-Date",
    "Build-Path",
    "Build-Tainted-By",
    "Installed-Build-Depends",
    "Environment",
];

/// `field_ordered_list(type)` — Ubuntu inserts Launchpad-Bugs-Fixed
/// after Closes in CTRL_FILE_CHANGES.
fn field_order(t: u32) -> Vec<&'static str> {
    if t == CTRL_FILE_CHANGES {
        if vendor_launchpad_bugs_fixed() {
            let mut v: Vec<&'static str> = CHANGES_ORDER_BASE.to_vec();
            let pos = v.iter().position(|f| *f == "Closes").unwrap() + 1;
            v.insert(pos, "Launchpad-Bugs-Fixed");
            v
        } else {
            CHANGES_ORDER_BASE.to_vec()
        }
    } else {
        BUILDDINFO_ORDER.to_vec()
    }
}

/// `HashCore::output` — ordered fields, drop_empty, deb822 escaping.
fn control_output(fields: &Fields, t: u32) -> String {
    let order = field_order(t);
    let mut keys: Vec<String> = fields.items.iter().map(|(k, _)| k.clone()).collect();
    keys.sort_by(|a, b| {
        let ia = order.iter().position(|k| k.eq_ignore_ascii_case(a));
        let ib = order.iter().position(|k| k.eq_ignore_ascii_case(b));
        match (ia, ib) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.cmp(b), // perl `$a cmp $b`
        }
    });
    keys.dedup();
    let mut out = String::new();
    for k in keys {
        let Some((_, value)) = fields.items.iter().find(|(kk, _)| kk == &k) else {
            continue;
        };
        if !value.chars().any(|c| !c.is_whitespace()) {
            continue; // drop_empty
        }
        let mut lines = value.split('\n');
        let first = lines.next().unwrap_or("");
        let mut kv = format!("{k}:");
        if !first.is_empty() {
            kv.push(' ');
            kv.push_str(first);
        }
        kv.push('\n');
        for line in lines {
            let line = line.trim_end();
            if line.is_empty() || line.chars().all(|c| c == '.') {
                kv.push_str(" .");
                kv.push_str(line);
                kv.push('\n');
            } else {
                kv.push(' ');
                kv.push_str(line);
                kv.push('\n');
            }
        }
        out.push_str(&kv);
    }
    out
}

/// Compression by filename extension.
fn compression_for(path: &str) -> Option<&'static str> {
    for (ext, name) in [
        (".gz", "gzip"),
        (".bz2", "bzip2"),
        (".lzma", "lzma"),
        (".xz", "xz"),
        (".zst", "zstd"),
    ] {
        if path.ends_with(ext) {
            return Some(name);
        }
    }
    None
}

fn note_read_ok() {
    dp::set_errno(&std::io::Error::from_raw_os_error(0));
}

/// `Dpkg::Control->load($file)` — decompress by extension, parse.
fn control_load(path: &str) -> Fields {
    let data = match fs::read(path) {
        Ok(d) => d,
        Err(e) => {
            dp::set_errno(&e);
            syserr(&format!("cannot read {path}"));
        }
    };
    let text = if compression_for(path).is_some() {
        decompress_any(path, &data)
    } else {
        note_read_ok();
        String::from_utf8_lossy(&data).to_string()
    };
    let mut fields = parse_stanzas(&text).into_iter().next().unwrap_or_default();
    // HashCore::parse unescape: continuation lines consisting solely of
    // dots lose their first dot (" ." → "", " .." → ".").
    for (_, v) in fields.items.iter_mut() {
        let mut parts: Vec<&str> = v.split('\n').collect();
        for line in parts.iter_mut().skip(1) {
            if !line.is_empty() && line.chars().all(|c| c == '.') {
                *line = &line[1..];
            }
        }
        *v = parts.join("\n");
    }
    fields
}

fn decompress_any(name: &str, data: &[u8]) -> String {
    let cmd = if name.ends_with(".gz") {
        "gzip"
    } else if name.ends_with(".xz") {
        "xz"
    } else if name.ends_with(".zst") {
        "zstd"
    } else if name.ends_with(".bz2") {
        "bzip2"
    } else if name.ends_with(".lzma") {
        "lzma"
    } else {
        return String::from_utf8_lossy(data).to_string();
    };
    match decompress_external(cmd, data) {
        Some(v) => {
            note_read_ok();
            String::from_utf8_lossy(&v).to_string()
        }
        None => {
            eprintln!("{name}: {cmd}: decoders failed");
            std::process::exit(2);
        }
    }
}

/// `cmd -d -c` on stdin.
fn decompress_external(cmd: &str, data: &[u8]) -> Option<Vec<u8>> {
    let mut child = Command::new(cmd)
        .arg("-d")
        .arg("-c")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut si) = child.stdin.take() {
        let _ = si.write_all(data);
    }
    let out = child.wait_with_output().ok()?;
    if out.status.success() {
        Some(out.stdout)
    } else {
        None
    }
}

/// `Dpkg::Control->save($file)` — output + compression by extension.
fn control_save(path: &str, fields: &Fields, t: u32) {
    let text = control_output(fields, t);
    if compression_for(path).is_none() {
        if let Err(e) = fs::write(path, text.as_bytes()) {
            dp::set_errno(&e);
            syserr(&format!("cannot write {path}"));
        }
    } else {
        let (cmd, args): (&str, &[&str]) = if path.ends_with(".gz") {
            ("gzip", &["-n", "-c"])
        } else if path.ends_with(".xz") {
            ("xz", &["-c"])
        } else if path.ends_with(".zst") {
            ("zstd", &["-c"])
        } else if path.ends_with(".bz2") {
            ("bzip2", &["-c"])
        } else {
            ("lzma", &["-c"])
        };
        let mut child = match Command::new(cmd)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                dp::set_errno(&e);
                syserr(&format!("cannot write {path}"));
            }
        };
        if let Some(mut si) = child.stdin.take() {
            let _ = si.write_all(text.as_bytes());
        }
        match child.wait_with_output() {
            Ok(o) if o.status.success() => {
                if let Err(e) = fs::write(path, &o.stdout) {
                    dp::set_errno(&e);
                    syserr(&format!("cannot write {path}"));
                }
            }
            _ => syserr(&format!("cannot write {path}")),
        }
    }
}

// ---------------------------------------------------------------------
// BpChecksums — Dpkg::Checksums with update/use_files_for_md5 options
// ---------------------------------------------------------------------

#[derive(Default)]
struct BpChecksums {
    files: Vec<String>,
    sizes: BTreeMap<String, u64>,
    sums: BTreeMap<(String, String), String>,
}

impl BpChecksums {
    /// `add_from_file($file, key => $key, update => $update)`.
    fn add_from_file(&mut self, path: &str, key: &str, update: bool) {
        if !self.sizes.contains_key(key) {
            self.files.push(key.to_string());
        }
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(e) => {
                dp::set_errno(&e);
                syserr(&format!("cannot fstat file {path}"));
            }
        };
        let size = meta.len();
        if !update {
            if let Some(&old) = self.sizes.get(key) {
                if old != size {
                    errorf(
                        "file %s has size %u instead of expected %u",
                        &[path, &size.to_string(), &old.to_string()],
                    );
                }
            }
        }
        self.sizes.insert(key.to_string(), size);
        let data = match fs::read(path) {
            Ok(d) => {
                note_read_ok();
                d
            }
            Err(e) => {
                dp::set_errno(&e);
                syserr(&format!("cannot open file {path}"));
            }
        };
        for alg in ["md5", "sha1", "sha256"] {
            let sum = checksum_hex(alg, &data);
            let k = (key.to_string(), alg.to_string());
            if !update {
                if let Some(old) = self.sums.get(&k) {
                    if old != &sum {
                        errorf(
                            "file %s has checksum %s instead of expected %s (algorithm %s)",
                            &[path, &sum, old, alg],
                        );
                    }
                }
            }
            self.sums.insert(k, sum);
        }
    }

    /// `add_from_control($ctrl)` — Checksums-{Md5,Sha1,Sha256}.
    fn add_from_control(&mut self, ctrl: &Fields) {
        for (field, alg) in [
            ("Checksums-Md5", "md5"),
            ("Checksums-Sha1", "sha1"),
            ("Checksums-Sha256", "sha256"),
        ] {
            if let Some(v) = ctrl.get(field) {
                self.add_from_string(alg, v);
            }
        }
    }

    fn add_from_string(&mut self, alg: &str, fieldtext: &str) {
        let want = match alg {
            "md5" => 32,
            "sha1" => 40,
            "sha256" => 64,
            _ => return,
        };
        for piece in fieldtext.split('\n') {
            let piece = piece.trim_start_matches(' ');
            if piece.is_empty() {
                continue;
            }
            let mut it = piece.split_whitespace();
            let (Some(sum), Some(size_s), Some(file)) = (it.next(), it.next(), it.next()) else {
                errorf("invalid line in %s checksums string: %s", &[alg, piece]);
            };
            let fname_ok = file.len() >= 2
                && file
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric())
                && file.chars().all(|c| {
                    c.is_ascii_alphanumeric()
                        || matches!(c, '-' | '+' | ':' | '.' | ',' | '=' | '_' | '~')
                });
            let sum_ok = sum.len() == want
                && sum
                    .chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
            let size_ok = !size_s.is_empty() && size_s.chars().all(|c| c.is_ascii_digit());
            if !fname_ok || !sum_ok || !size_ok || it.next().is_some() {
                errorf("invalid line in %s checksums string: %s", &[alg, piece]);
            }
            let size: u64 = size_s.parse().unwrap_or(u64::MAX);
            let key = (file.to_string(), alg.to_string());
            if let Some(old) = self.sums.get(&key) {
                if old != sum {
                    errorf(
                        "conflicting checksums '{old}' and '{sum}' for file '{file}'",
                        &[],
                    );
                }
            }
            if let Some(&old) = self.sizes.get(file) {
                if old != size {
                    errorf(
                        "conflicting file sizes '{old}' and '{size}' for file '{file}'",
                        &[],
                    );
                }
            }
            if !self.sizes.contains_key(file) {
                self.files.push(file.to_string());
            }
            self.sums.insert(key, sum.to_string());
            self.sizes.insert(file.to_string(), size);
        }
    }

    fn get_checksum(&self, file: &str, alg: &str) -> Option<&str> {
        self.sums
            .get(&(file.to_string(), alg.to_string()))
            .map(|s| s.as_str())
    }
    fn get_size(&self, file: &str) -> Option<u64> {
        self.sizes.get(file).copied()
    }
    fn export_to_string(&self, alg: &str) -> String {
        let mut res = String::new();
        for f in &self.files {
            if let (Some(sum), Some(size)) = (self.get_checksum(f, alg), self.get_size(f)) {
                res.push_str(&format!("\n{sum} {size} {f}"));
            }
        }
        res
    }
    fn export_to_control(&self, fields: &mut Fields) {
        for (alg, name) in [
            ("md5", "Checksums-Md5"),
            ("sha1", "Checksums-Sha1"),
            ("sha256", "Checksums-Sha256"),
        ] {
            fields.set(name, &self.export_to_string(alg));
        }
    }
}

fn checksum_hex(alg: &str, data: &[u8]) -> String {
    use md5::Digest;
    match alg {
        "md5" => {
            let mut h = md5::Md5::new();
            h.update(data);
            hex_lower(&h.finalize())
        }
        "sha1" => {
            let mut h = sha1::Sha1::new();
            h.update(data);
            hex_lower(&h.finalize())
        }
        _ => {
            let mut h = sha2::Sha256::new();
            h.update(data);
            hex_lower(&h.finalize())
        }
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------------
// dpkg-architecture -f environment import
// ---------------------------------------------------------------------

fn arch_env(opts: &Opts) {
    let mut argv: Vec<String> = vec!["dpkg-architecture".into(), "-f".into()];
    if perl_true(&opts.host_arch) {
        argv.push("--host-arch".into());
        argv.push(opts.host_arch.clone());
    }
    if perl_true(&opts.host_type) {
        argv.push("--host-type".into());
        argv.push(opts.host_type.clone());
    }
    if perl_true(&opts.target_arch) {
        argv.push("--target-arch".into());
        argv.push(opts.target_arch.clone());
    }
    if perl_true(&opts.target_type) {
        argv.push("--target-type".into());
        argv.push(opts.target_type.clone());
    }
    // open '-|' — spawn failure → subprocerr with unchanged $?.
    let mut child = match Command::new(&argv[0])
        .args(&argv[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            dp::set_errno(&e);
            subprocerr("dpkg-architecture");
        }
    };
    let mut out = child.stdout.take().unwrap();
    let mut text = String::new();
    let _ = out.read_to_string(&mut text);
    let st = child.wait().map(from_exit).unwrap_or(WaitStatus::Failed);
    set_wait(st);
    if !st.is_success() {
        subprocerr("dpkg-architecture");
    }
    // successful read + close → $! = 0
    note_read_ok();
    for raw_line in text.split_inclusive('\n') {
        // chomp — strip one trailing "\n"
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        if let Some((k, v)) = line.split_once('=') {
            dp_env_set(k, v);
        } else {
            // value undef → $ENV{$key} = undef deletes
            dp_env_set_opt(line, None);
        }
    }
    if !text.ends_with('\n') && !text.is_empty() {
        let line = text.rsplit('\n').next().unwrap_or("");
        if !line.is_empty() {
            if let Some((k, v)) = line.split_once('=') {
                dp_env_set(k, v);
            } else {
                dp_env_set_opt(line, None);
            }
        }
    }
}

// ---------------------------------------------------------------------
// pipeline helpers
// ---------------------------------------------------------------------

fn mustsetvar<'a>(var: Option<&'a str>, text: &str) -> &'a str {
    match var {
        Some(v) => {
            info(&format!("{text} {v}"));
            v
        }
        None => errorf("unable to determine %s", &[text]),
    }
}

/// describe_build — fileomitted checks: `!~ m/\.$ext$/m` semantics —
/// a ".EXT" suffix at end of any line of the Files field value.
/// `fileomitted($files, qr/$regex$/m)` — undef $files warns once per
/// call at HashCore... actually fileomitted is at script line 1028.
fn fileomitted(files: Option<&str>, suffixes: &[&str]) -> bool {
    match files {
        Some(f) => !suffixes.iter().any(|suf| {
            // m/$regex$/m — suffix at end of any line
            f.split('\n').any(|l| {
                let l = l.strip_suffix('\r').unwrap_or(l);
                l.ends_with(suf)
            })
        }),
        None => {
            dp::perl_warn(
                "Use of uninitialized value $files in pattern match (m//)",
                &opts_prog0(),
                1028,
            );
            true
        }
    }
}

/// `describe_build($files)` — lazy && chain, exact warning counts.
fn describe_build(files: Option<&str>) -> &'static str {
    // compression_get_file_extension_regex = xz|bz2|lzma|gz
    let ext = [".xz", ".bz2", ".lzma", ".gz"];
    let has_ext =
        |base: &str| -> Vec<String> { ext.iter().map(|e| format!("{base}{e}")).collect() };
    let diff: Vec<String> = has_ext(".diff.");
    let dtar: Vec<String> = has_ext(".debian.tar.");
    let orig: Vec<String> = has_ext(".orig.tar.");
    let diff_r: Vec<&str> = diff.iter().map(|s| s.as_str()).collect();
    let dtar_r: Vec<&str> = dtar.iter().map(|s| s.as_str()).collect();
    let orig_r: Vec<&str> = orig.iter().map(|s| s.as_str()).collect();
    if fileomitted(files, &[".deb"]) {
        if fileomitted(files, &diff_r) && fileomitted(files, &dtar_r) {
            "source-only upload: Debian-native package"
        } else if fileomitted(files, &orig_r) {
            "source-only, diff-only upload (original source NOT included)"
        } else {
            "source-only upload (original source is included)"
        }
    } else if fileomitted(files, &[".dsc"]) {
        "binary-only upload (no source included)"
    } else if fileomitted(files, &diff_r) && fileomitted(files, &dtar_r) {
        "full upload; Debian-native package (full source is included)"
    } else if fileomitted(files, &orig_r) {
        "binary and diff upload (original source NOT included)"
    } else {
        "full upload (original source is included)"
    }
}

fn update_files_field(changes: &mut Fields, sums: &BpChecksums, filename: &str) {
    let md5 = sums.get_checksum(filename, "md5");
    let size = sums.get_size(filename);
    let Some(v) = changes.get("Files").map(|s| s.to_string()) else {
        // `$ctrl->{'Files'} =~ s///` on undef — one uninit warning,
        // no substitution.
        dp::perl_warn(
            "Use of uninitialized value in substitution (s///)",
            &opts_prog0(),
            982,
        );
        return;
    };
    {
        let mut out = String::new();
        for (i, line) in v.split('\n').enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push_str(&update_files_line(line, md5, size, filename));
        }
        changes.set("Files", &out);
    }
}

/// `s/^md5re\s+\d+\s+(\S+\s+\S+\s+\Qfile\E)$/$md5 $size $1/m` on one
/// line of the Files field ("md5 size section priority filename").
fn update_files_line(line: &str, md5: Option<&str>, size: Option<u64>, filename: &str) -> String {
    let t = line.strip_suffix('\r').unwrap_or(line);
    let mut it = t.split_whitespace();
    let (Some(sum), Some(sz), Some(a), Some(b), Some(f)) =
        (it.next(), it.next(), it.next(), it.next(), it.next())
    else {
        return line.to_string();
    };
    if it.next().is_some() {
        return line.to_string();
    }
    let sum_ok = sum.len() == 32 && sum.chars().all(|c| c.is_ascii_hexdigit());
    let sz_ok = !sz.is_empty() && sz.chars().all(|c| c.is_ascii_digit());
    if !sum_ok || !sz_ok || f != filename {
        return line.to_string();
    }
    // replacement interpolation — undef vars warn per match.
    if md5.is_none() {
        dp::perl_warn(
            "Use of uninitialized value $md5sum in substitution (s///)",
            &opts_prog0(),
            982,
        );
    }
    if size.is_none() {
        dp::perl_warn(
            "Use of uninitialized value $size in substitution (s///)",
            &opts_prog0(),
            982,
        );
    }
    format!("{} {} {a} {b} {f}", md5.unwrap_or(""), size.unwrap_or(0))
}

fn signkey_validate(key: &KeyHandle) {
    if key.typ != "keyid" {
        return;
    }
    if key.handle.len() <= 8 {
        error(
            "short OpenPGP key IDs are broken; please use key fingerprints in -k or DEB_SIGN_KEYID instead",
        );
    } else if key.handle.len() <= 16 {
        warning(
            "long OpenPGP key IDs are strongly discouraged; please use key fingerprints in -k or DEB_SIGN_KEYID instead",
        );
    }
}

fn signfile(openpgp: &OpenPGP, key: &mut KeyHandle, file: &str) {
    printcmd(&[format!("signfile {file}")]);
    let signdir = tempdir_clean("dpkg-sign");
    let signfile_path = format!("{signdir}/{file}");
    let src = format!("../{file}");
    let mut buf = match fs::read(&src) {
        Ok(d) => d,
        Err(e) => {
            dp::set_errno(&e);
            syserr(&format!("cannot read {src}"));
        }
    };
    buf.push(b'\n');
    if let Err(e) = fs::write(&signfile_path, &buf) {
        dp::set_errno(&e);
        syserr(&format!("cannot write {signfile_path}"));
    }
    let asc = format!("{signfile_path}.asc");
    let status = openpgp.inline_sign(&signfile_path, &asc, key);
    if status == OPENPGP_OK {
        let dst = format!("../{file}");
        if fs::rename(&asc, &dst).is_err() {
            match fs::copy(&asc, &dst) {
                Ok(_) => {
                    let _ = fs::remove_file(&asc);
                }
                Err(e) => {
                    dp::set_errno(&e);
                    syserr(&format!("cannot move {asc} to {dst}"));
                }
            }
        }
    } else {
        errorf(
            "failed to sign %s file: %s",
            &[file, openpgp_error_string(status)],
        );
    }
    // File::Temp CLEANUP — object destroyed at sub end.
    remove_dir_all(&signdir);
}

// ---------------------------------------------------------------------
// rules-requires-root
// ---------------------------------------------------------------------

fn target_official(t: &str) -> bool {
    matches!(
        t,
        "clean"
            | "build"
            | "build-arch"
            | "build-indep"
            | "binary"
            | "binary-arch"
            | "binary-indep"
    )
}
fn target_legacy_root(t: &str) -> bool {
    matches!(t, "clean" | "binary" | "binary-arch" | "binary-indep")
}

fn get_build_api(ctrl: &ControlInfo) -> i32 {
    let src = &ctrl.source;
    let field = |name: &str| src.get(name).map(|s| s.to_string());
    let mut err_buf: Vec<u8> = Vec::new();
    match get_build_api_level(&field, true, "dpkg-buildpackage", &mut err_buf) {
        Ok(level) => level.trim().parse::<i32>().unwrap_or(0),
        Err(_) => {
            eprint!("{}", String::from_utf8_lossy(&err_buf));
            die_after_external();
        }
    }
}

/// parse_rules_requires_root — mutates opts.rootcommand (fakeroot
/// default) and DEB_* env; returns the keyword set.
fn parse_rules_requires_root(ctrl: &ControlInfo, opts: &mut Opts) -> BTreeMap<String, ()> {
    let rrr_default = if get_build_api(ctrl) >= 1 {
        "no"
    } else {
        "binary-targets"
    };
    let rrr = opts
        .rrr_override
        .clone()
        .or_else(|| {
            ctrl.source
                .get("Rules-Requires-Root")
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| rrr_default.to_string());

    let mut rrr_map: BTreeMap<String, ()> = BTreeMap::new();
    let mut keywords_base = 0usize;
    let mut keywords_impl = 0usize;

    for keyword in perl_split_space(&rrr) {
        if keyword.contains('/') {
            if let Some(rest) = keyword.strip_prefix("dpkg/target/") {
                if target_official(rest) {
                    errorf(
                        "disallowed target in %s field keyword \"%s\"",
                        &["Rules-Requires-Root", &keyword],
                    );
                }
            } else if let Some(rest) = keyword.strip_prefix("dpkg/") {
                if rest != "target-subcommand" {
                    errorf(
                        "%s field keyword \"%s\" is unknown in dpkg namespace",
                        &["Rules-Requires-Root", &keyword],
                    );
                }
            }
            keywords_impl += 1;
        } else {
            let lc = keyword.to_lowercase();
            if keyword != lc && (lc == "no" || lc == "binary-targets") {
                errorf(
                    "%s field keyword \"%s\" is uppercase; use \"%s\" instead",
                    &["Rules-Requires-Root", &keyword, &lc],
                );
            } else if lc == "yes" {
                errorf(
                    "%s field keyword \"%s\" is invalid; use \"%s\" instead",
                    &["Rules-Requires-Root", &keyword, "binary-targets"],
                );
            } else if keyword != "no" && keyword != "binary-targets" {
                warningf(
                    "%s field keyword \"%s\" is unknown",
                    &["Rules-Requires-Root", &keyword],
                );
            }
            keywords_base += 1;
        }
        if rrr_map.insert(keyword.clone(), ()).is_some() {
            errorf(
                "field %s contains duplicate keyword \"%s\"",
                &["Rules-Requires-Root", &keyword],
            );
        }
    }

    if opts.call_target_as_root || !rrr_map.contains_key("no") {
        setup_rootcommand(opts);
    }

    let keys: Vec<&str> = rrr_map.keys().map(|s| s.as_str()).collect();
    dp_env_set("DEB_RULES_REQUIRES_ROOT", &keys.join(" "));

    if keywords_base > 1 || (keywords_base > 0 && keywords_impl > 0) {
        errorf(
            "%s field contains both global and implementation specific keywords",
            &["Rules-Requires-Root"],
        );
    } else if keywords_impl > 0 {
        dp_env_set("DEB_GAIN_ROOT_CMD", &opts.rootcommand.join(" "));
    } else {
        dp_env_set_opt("DEB_GAIN_ROOT_CMD", None);
    }

    rrr_map
}

fn setup_rootcommand(opts: &mut Opts) {
    let euid = geteuid();
    if euid == 0 {
        if !opts.rootcommand.is_empty() {
            warning("using a gain-root-command while being root");
        }
    } else if opts.rootcommand.is_empty() {
        opts.rootcommand.push("fakeroot".to_string());
    }
    if !opts.rootcommand.is_empty() && find_command(&opts.rootcommand[0]).is_none() {
        if opts.rootcommand[0] == "fakeroot" && euid != 0 {
            errorf(
                "fakeroot not found, either install the fakeroot\npackage, specify a command with the -r option, or run this as root",
                &[],
            );
        } else {
            errorf("gain-root-command '%s' not found", &[&opts.rootcommand[0]]);
        }
    }
}

fn geteuid() -> u32 {
    if let Ok(s) = fs::read_to_string("/proc/self/status") {
        for line in s.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                return rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
            }
        }
    }
    Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
        .unwrap_or(65534)
}

fn rules_requires_root(rrr: &BTreeMap<String, ()>, call_as_root: bool, target: &str) -> bool {
    if call_as_root {
        return true;
    }
    if rrr.contains_key(&format!("dpkg/target/{target}")) {
        return true;
    }
    rrr.contains_key("binary-targets") && target_legacy_root(target)
}

fn run_rules_cond_root(opts: &Opts, rrr: &BTreeMap<String, ()>, target: &str) {
    let mut cmd: Vec<String> = Vec::new();
    if rules_requires_root(rrr, opts.call_target_as_root, target) {
        cmd.extend(opts.rootcommand.iter().cloned());
    }
    cmd.extend(opts.debian_rules.iter().cloned());
    cmd.push(target.to_string());
    run_cmd(&cmd);
}

// ---------------------------------------------------------------------
// hooks
// ---------------------------------------------------------------------

struct HookVars<'a> {
    pkg: &'a str,
    version: &'a str,
    sversion: &'a str,
    uversion: &'a str,
}

fn run_hook(opts: &Opts, name: &str, enabled: bool, env: &[(&str, String)], vars: &HookVars) {
    let cmd = opts.hooks.get(name).cloned().unwrap_or_default();
    if cmd.is_empty() {
        return;
    }
    info(&format!("running hook {name}"));
    let mut hook_vars: BTreeMap<String, String> = BTreeMap::new();
    hook_vars.insert("%".into(), "%".into());
    hook_vars.insert("a".into(), if enabled { "1" } else { "0" }.into());
    hook_vars.insert("p".into(), vars.pkg.to_string());
    hook_vars.insert("v".into(), vars.version.to_string());
    hook_vars.insert("s".into(), vars.sversion.to_string());
    hook_vars.insert("u".into(), vars.uversion.to_string());
    let mut out = String::new();
    let mut chars = cmd.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.next() {
                Some(v) => {
                    let key = v.to_string();
                    if let Some(val) = hook_vars.get(&key) {
                        out.push_str(val);
                    } else {
                        warningf("unknown %% substitution in hook: %%%s", &[&key]);
                        out.push('%');
                        out.push(v);
                    }
                }
                None => out.push('%'),
            }
        } else {
            out.push(c);
        }
    }
    let mut full_env: Vec<(String, String)> = env
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
    full_env.push(("DPKG_BUILDPACKAGE_HOOK_NAME".into(), name.to_string()));
    let mut saved: Vec<(String, Option<String>)> = Vec::new();
    for (k, v) in &full_env {
        saved.push((k.clone(), std::env::var(k).ok()));
        dp_env_set(k, v);
    }
    run_cmd(&[out]);
    for (k, old) in saved {
        dp_env_set_opt(&k, old.as_deref());
    }
}

/// `--hook-<name>` validation set (the 12 hooks).
pub fn is_hook_name(name: &str) -> bool {
    matches!(
        name,
        "preinit"
            | "init"
            | "preclean"
            | "source"
            | "build"
            | "binary"
            | "buildinfo"
            | "changes"
            | "postclean"
            | "check"
            | "sign"
            | "done"
    )
}

// ---------------------------------------------------------------------
// Opts — parsed command state
// ---------------------------------------------------------------------

pub struct Opts {
    pub admindir: Option<String>,
    pub debian_rules: Vec<String>,
    pub rootcommand: Vec<String>,
    pub signbackend: Option<String>,
    pub signcommand: Option<String>,
    pub preclean: bool,
    pub postclean: bool,
    pub sanitize_env: bool,
    pub parallel: Option<String>,
    pub parallel_force: bool,
    pub checkbuilddep: bool,
    pub check_builtin_builddep: bool,
    pub source_opts: Vec<String>,
    pub check_command: Option<String>,
    pub check_opts: Vec<String>,
    pub signpause: bool,
    pub signkeyfile: Option<String>,
    pub signkeyid: Option<String>,
    pub signforce: bool,
    pub signreleased: bool,
    pub signsource: bool,
    pub signbuildinfo: bool,
    pub signchanges: bool,
    pub host_arch: String,
    pub host_type: String,
    pub target_arch: String,
    pub target_type: String,
    pub build_profiles: Vec<String>,
    pub rrr_override: Option<String>,
    pub call_target: Vec<String>,
    pub call_target_as_root: bool,
    pub since: Option<String>,
    pub maint: Option<String>,
    pub changedby: Option<String>,
    pub desc: Option<String>,
    pub buildinfo_file: Option<String>,
    pub buildinfo_opts: Vec<String>,
    pub changes_file: Option<String>,
    pub changes_opts: Vec<String>,
    pub hooks: BTreeMap<String, String>,
    pub prog0: String,
}

impl Default for Opts {
    fn default() -> Self {
        let mut hooks = BTreeMap::new();
        for h in [
            "preinit",
            "init",
            "preclean",
            "source",
            "build",
            "binary",
            "buildinfo",
            "changes",
            "postclean",
            "check",
            "sign",
            "done",
        ] {
            hooks.insert(h.to_string(), String::new());
        }
        Opts {
            admindir: None,
            debian_rules: vec!["debian/rules".into()],
            rootcommand: Vec::new(),
            signbackend: None,
            signcommand: None,
            preclean: true,
            postclean: false,
            sanitize_env: false,
            parallel: None,
            parallel_force: false,
            checkbuilddep: true,
            check_builtin_builddep: true,
            source_opts: Vec::new(),
            check_command: std::env::var("DEB_CHECK_COMMAND").ok(),
            check_opts: Vec::new(),
            signpause: false,
            signkeyfile: std::env::var("DEB_SIGN_KEYFILE").ok(),
            signkeyid: std::env::var("DEB_SIGN_KEYID").ok(),
            signforce: false,
            signreleased: true,
            signsource: true,
            signbuildinfo: true,
            signchanges: true,
            host_arch: String::new(),
            host_type: String::new(),
            target_arch: String::new(),
            target_type: String::new(),
            build_profiles: Vec::new(),
            rrr_override: None,
            call_target: Vec::new(),
            call_target_as_root: false,
            since: None,
            maint: None,
            changedby: None,
            desc: None,
            buildinfo_file: None,
            buildinfo_opts: Vec::new(),
            changes_file: None,
            changes_opts: Vec::new(),
            hooks,
            prog0: "dpkg-buildpackage".into(),
        }
    }
}

// ---------------------------------------------------------------------
// entry point
// ---------------------------------------------------------------------

pub fn run(opts: &mut Opts, build_opts: &mut BuildOptions) -> i32 {
    PROG0.with(|p| *p.borrow_mut() = opts.prog0.clone());
    dp::set_progname(&progname0(&opts.prog0));

    // ---- post-@ARGV option processing ----
    if !opts.call_target.is_empty() {
        let targets = opts.call_target.join(",");
        set_build_type_from_targets(&targets, "--rules-target");
    }

    let (mut buildtarget, binarytarget) = if build_has_all(BUILD_BINARY) {
        ("build".to_string(), "binary".to_string())
    } else if build_has_any(BUILD_ARCH_DEP) {
        ("build-arch".to_string(), "binary-arch".to_string())
    } else if build_has_any(BUILD_ARCH_INDEP) {
        ("build-indep".to_string(), "binary-indep".to_string())
    } else {
        ("build".to_string(), "binary".to_string())
    };

    if !opts.preclean {
        if build_has_any(BUILD_DEFAULT) {
            set_build_type(BUILD_BINARY, "-nc");
        }
        if build_is(BUILD_SOURCE) {
            opts.checkbuilddep = false;
        }
    }

    if opts.call_target_as_root && opts.call_target.is_empty() {
        errorf(
            "option %s is only meaningful with option %s",
            &["--as-root", "--rules-target"],
        );
    }

    if let Some(c) = opts.check_command.clone() {
        if perl_true(&c) && find_command(&c).is_none() {
            errorf("check-command '%s' not found", &[&c]);
        }
    }
    if opts.signcommand.as_deref().is_some_and(perl_true) {
        let c = opts.signcommand.clone().unwrap();
        if find_command(&c).is_none() {
            errorf("sign-command '%s' not found", &[&c]);
        }
    }

    if opts.parallel.is_none() && !build_opts.has("parallel") {
        opts.parallel = Some("auto".into());
    }

    // run_hook('preinit') — before env prep; vars all empty.
    let empty_vars = HookVars {
        pkg: "",
        version: "",
        sversion: "",
        uversion: "",
    };
    run_hook(opts, "preinit", true, &[], &empty_vars);

    // parallel resolution + BuildOptions export
    if let Some(par) = opts.parallel.clone() {
        let p = if par == "auto" { getconf_nproc() } else { par };
        if opts.parallel_force {
            let cur = if std::env::var_os("MAKEFLAGS").is_some() {
                std::env::var("MAKEFLAGS").unwrap_or_default()
            } else {
                String::new()
            };
            dp_env_set("MAKEFLAGS", &format!("{cur} -j{p}"));
        }
        build_opts.set("parallel", Some(&p));
    }
    build_opts.export();

    if build_opts.has("terse") {
        let cur = if std::env::var_os("MAKEFLAGS").is_some() {
            std::env::var("MAKEFLAGS").unwrap_or_default()
        } else {
            String::new()
        };
        dp_env_set("MAKEFLAGS", &format!("{cur} --no-print-directory"));
    }

    set_build_profiles(&opts.build_profiles);

    // changelog_parse() — first entry of debian/changelog.
    let changelog = sigmaos_dpkg_genchanges::changelog_parse_head();
    // successful open/read/close → $! = 0
    note_read_ok();

    // debian/control
    let ctrl = ControlInfo::load("debian/control");
    note_read_ok();

    let rrr = parse_rules_requires_root(&ctrl, opts);

    // mustsetvar chain
    let pkg = mustsetvar(changelog.get("Source"), "source package").to_string();
    let version = mustsetvar(changelog.get("Version"), "source version").to_string();
    let v = DpkgVersionFull::new(&version);
    if let Err(e) = version_check(&v) {
        error(&e);
    }
    let sversion = v.as_string_no_epoch();
    let uversion = v.upstream().to_string();
    let distribution = mustsetvar(changelog.get("Distribution"), "source distribution").to_string();
    // perl `if ($changedby) ... elsif ($maint)` — truthiness, not
    // definedness ('': false).
    let maintainer = if opts.changedby.as_deref().is_some_and(perl_true) {
        opts.changedby.clone().unwrap()
    } else if opts.maint.as_deref().is_some_and(perl_true) {
        opts.maint.clone().unwrap()
    } else {
        mustsetvar(changelog.get("Maintainer"), "source changed by").to_string()
    };

    // SOURCE_DATE_EPOCH ||= timestamp || time
    let sde = std::env::var("SOURCE_DATE_EPOCH").unwrap_or_default();
    if !perl_true(&sde) {
        let ts = changelog.get("Timestamp").unwrap_or("");
        let val = if perl_true(ts) {
            ts.to_string()
        } else {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs().to_string())
                .unwrap_or_else(|_| "0".into())
        };
        dp_env_set("SOURCE_DATE_EPOCH", &val);
    }

    arch_env(opts);

    let arch = if build_has_any(BUILD_ARCH_DEP) {
        mustsetvar(
            std::env::var("DEB_HOST_ARCH").ok().as_deref(),
            "host architecture",
        )
        .to_string()
    } else if build_has_any(BUILD_ARCH_INDEP) {
        "all".into()
    } else if build_has_any(BUILD_SOURCE) {
        "source".into()
    } else {
        dp::perl_warn(
            "Use of uninitialized value $arch in concatenation (.) or string",
            &opts.prog0,
            563,
        );
        String::new()
    };

    let pv = format!("{pkg}_{sversion}");
    let pva = format!("{pkg}_{sversion}_{arch}");

    // signing setup
    let (signkeytype, signkeyhandle) = if let Some(f) = &opts.signkeyfile {
        ("keyfile", bsd_glob_tilde(f))
    } else if let Some(id) = &opts.signkeyid {
        ("autoid", id.clone())
    } else {
        ("userid", maintainer.clone())
    };
    let mut signkey = KeyHandle::new(signkeytype, &signkeyhandle);
    signkey_validate(&signkey);

    let openpgp = match opts.signbackend.as_deref() {
        None | Some("auto") => {
            OpenPGP::new(None, opts.signcommand.as_deref(), signkey.needs_keystore())
        }
        Some(b) => OpenPGP::load_explicit(b, opts.signcommand.as_deref()),
    };

    let mut signsource = opts.signsource;
    let mut signbuildinfo = opts.signbuildinfo;
    let mut signchanges = opts.signchanges;
    let mut signreleased = opts.signreleased;

    if !openpgp.can_use_secrets(&signkey) {
        signsource = false;
        signbuildinfo = false;
        signchanges = false;
    } else if opts.signforce {
        signsource = true;
        signbuildinfo = true;
        signchanges = true;
    } else if (signsource || signbuildinfo || signchanges) && distribution == "UNRELEASED" {
        signreleased = false;
        signsource = false;
        signbuildinfo = false;
        signchanges = false;
    }

    if signsource && build_has_none(BUILD_SOURCE) {
        signsource = false;
    }

    if opts.sanitize_env {
        vendor_sanitize_environment();
    }

    // ---- pipeline ----
    let vars = HookVars {
        pkg: &pkg,
        version: &version,
        sversion: &sversion,
        uversion: &uversion,
    };

    run_hook(opts, "init", true, &[], &vars);

    if !is_executable("debian/rules") {
        warning("debian/rules is not executable; fixing that");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions("debian/rules", fs::Permissions::from_mode(0o755));
        }
    }

    if opts.call_target.is_empty() {
        let mut c = vec!["dpkg-source".to_string()];
        c.extend(opts.source_opts.iter().cloned());
        c.extend(["--before-build".into(), ".".into()]);
        run_cmd(&c);
    }

    if opts.checkbuilddep {
        let mut copts: Vec<String> = Vec::new();
        if build_has_none(BUILD_ARCH_DEP) {
            copts.push("-A".into());
        }
        if build_has_none(BUILD_ARCH_INDEP) {
            copts.push("-B".into());
        }
        if !opts.check_builtin_builddep {
            copts.push("-I".into());
        }
        if let Some(a) = &opts.admindir {
            copts.push(format!("--admindir={a}"));
        }
        let mut c = vec!["dpkg-checkbuilddeps".to_string()];
        c.extend(copts);
        match perl_system_at(&c, 639) {
            WaitStatus::Exited(0) => {}
            WaitStatus::Exited(_) => {
                warning("build dependencies/conflicts unsatisfied; aborting");
                warning("(Use -d flag to override.)");
                std::process::exit(3);
            }
            _ => subprocerr("dpkg-checkbuilddeps"),
        }
    }

    for t in opts.call_target.clone() {
        run_rules_cond_root(opts, &rrr, &t);
    }
    if !opts.call_target.is_empty() {
        return 0;
    }

    run_hook(opts, "preclean", opts.preclean, &[], &vars);
    if opts.preclean {
        run_rules_cond_root(opts, &rrr, "clean");
    }

    run_hook(
        opts,
        "source",
        build_has_any(BUILD_SOURCE),
        &[(
            "DPKG_BUILDPACKAGE_HOOK_SOURCE_OPTIONS",
            opts.source_opts.join(" "),
        )],
        &vars,
    );

    if build_has_any(BUILD_SOURCE) {
        if !opts.preclean {
            warning(
                "building a source package without cleaning up as you asked; it might contain undesired files",
            );
        }
        let mut c = vec!["dpkg-source".to_string()];
        c.extend(opts.source_opts.iter().cloned());
        c.extend(["-b".into(), ".".into()]);
        run_cmd(&c);
    }

    let build_types = get_build_options_from_type();

    if build_has_any(BUILD_BINARY) {
        // build_target_fallback
        if rules_requires_root(&rrr, opts.call_target_as_root, &binarytarget)
            && buildtarget != "build"
            && opts.debian_rules.len() == 1
            && get_build_api(&ctrl) < 1
        {
            let mut pkg_arch = 0u32;
            for b in &ctrl.packages {
                if b.get("Architecture") == Some("all") {
                    pkg_arch |= BUILD_ARCH_INDEP;
                } else {
                    pkg_arch |= BUILD_ARCH_DEP;
                }
            }
            if pkg_arch != BUILD_BINARY {
                let mut cmd: Vec<String> = vec!["make".into(), "-f".into()];
                cmd.extend(opts.debian_rules.iter().cloned());
                cmd.extend(["-qn".into(), buildtarget.clone()]);
                let cmdline = format!(
                    "make -f {} -qn {}",
                    opts.debian_rules.join(" "),
                    buildtarget
                );
                let st = Command::new(&cmd[0])
                    .args(&cmd[1..])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(from_exit)
                    .unwrap_or(WaitStatus::Failed);
                set_wait(st);
                match st {
                    WaitStatus::Exited(2) => {
                        warningf(
                            "%s must be updated to support the 'build-arch' and 'build-indep' targets (at least '%s' seems to be missing)",
                            &[&opts.debian_rules.join(" "), &buildtarget],
                        );
                        buildtarget = "build".into();
                    }
                    WaitStatus::Exited(_) => {}
                    _ => subprocerr(&cmdline),
                }
            }
        }

        if rules_requires_root(&rrr, opts.call_target_as_root, &binarytarget) {
            run_hook(
                opts,
                "build",
                true,
                &[("DPKG_BUILDPACKAGE_HOOK_BUILD_TARGET", buildtarget.clone())],
                &vars,
            );
            let mut c = opts.debian_rules.clone();
            c.push(buildtarget.clone());
            run_cmd(&c);
        } else {
            run_hook(opts, "build", false, &[], &vars);
        }
    }

    if build_has_any(BUILD_BINARY) {
        run_hook(
            opts,
            "binary",
            true,
            &[("DPKG_BUILDPACKAGE_HOOK_BINARY_TARGET", binarytarget.clone())],
            &vars,
        );
        run_rules_cond_root(opts, &rrr, &binarytarget);
    }

    let buildinfo_file = opts
        .buildinfo_file
        .clone()
        .unwrap_or_else(|| format!("../{pva}.buildinfo"));
    let mut buildinfo_opts = opts.buildinfo_opts.clone();
    if build_has_none(BUILD_DEFAULT) {
        buildinfo_opts.push(format!("--build={build_types}"));
    }
    if let Some(a) = &opts.admindir {
        buildinfo_opts.push(format!("--admindir={a}"));
    }
    buildinfo_opts.push(format!("-O{buildinfo_file}"));

    run_hook(
        opts,
        "buildinfo",
        true,
        &[(
            "DPKG_BUILDPACKAGE_HOOK_BUILDINFO_OPTIONS",
            buildinfo_opts.join(" "),
        )],
        &vars,
    );
    let mut c = vec!["dpkg-genbuildinfo".to_string()];
    c.extend(buildinfo_opts);
    run_cmd(&c);

    let changes_file = opts
        .changes_file
        .clone()
        .unwrap_or_else(|| format!("../{pva}.changes"));
    let mut changes_opts = opts.changes_opts.clone();
    if build_has_none(BUILD_DEFAULT) {
        changes_opts.push(format!("--build={build_types}"));
    }
    if let Some(m) = &opts.maint {
        changes_opts.push(format!("-m{m}"));
    }
    if let Some(e) = &opts.changedby {
        changes_opts.push(format!("-e{e}"));
    }
    if let Some(s) = &opts.since {
        changes_opts.push(format!("-v{s}"));
    }
    if let Some(d) = &opts.desc {
        changes_opts.push(format!("-C{d}"));
    }
    changes_opts.push(format!("-O{changes_file}"));

    run_hook(
        opts,
        "changes",
        true,
        &[(
            "DPKG_BUILDPACKAGE_HOOK_CHANGES_OPTIONS",
            changes_opts.join(" "),
        )],
        &vars,
    );
    let mut c = vec!["dpkg-genchanges".to_string()];
    c.extend(changes_opts);
    run_cmd(&c);
    let mut changes = control_load(&changes_file);

    run_hook(opts, "postclean", opts.postclean, &[], &vars);
    if opts.postclean {
        run_rules_cond_root(opts, &rrr, "clean");
    }

    let mut c = vec!["dpkg-source".to_string()];
    c.extend(opts.source_opts.iter().cloned());
    c.extend(["--after-build".into(), ".".into()]);
    run_cmd(&c);

    info(describe_build(changes.get("Files")));

    run_hook(
        opts,
        "check",
        opts.check_command.is_some(),
        &[(
            "DPKG_BUILDPACKAGE_HOOK_CHECK_OPTIONS",
            opts.check_opts.join(" "),
        )],
        &vars,
    );
    if let Some(cc) = &opts.check_command {
        let mut c = vec![cc.clone()];
        c.extend(opts.check_opts.iter().cloned());
        c.push(changes_file.clone());
        run_cmd(&c);
    }

    if opts.signpause && (signsource || signbuildinfo || signchanges) {
        println!("Press <enter> to start the signing process.");
        let mut buf = [0u8; 1];
        let _ = std::io::stdin().read(&mut buf);
    }

    run_hook(
        opts,
        "sign",
        signsource || signbuildinfo || signchanges,
        &[],
        &vars,
    );

    if signsource {
        signfile(&openpgp, &mut signkey, &format!("{pv}.dsc"));
        let mut buildinfo = control_load(&buildinfo_file);
        let mut sums = BpChecksums::default();
        sums.add_from_control(&buildinfo);
        sums.add_from_file(&format!("../{pv}.dsc"), &format!("{pv}.dsc"), true);
        sums.export_to_control(&mut buildinfo);
        control_save(&buildinfo_file, &buildinfo, CTRL_FILE_BUILDINFO);
    }
    if signbuildinfo {
        signfile(&openpgp, &mut signkey, &format!("{pva}.buildinfo"));
    }
    if signsource || signbuildinfo {
        let mut sums = BpChecksums::default();
        sums.add_from_control(&changes);
        if signsource {
            sums.add_from_file(&format!("../{pv}.dsc"), &format!("{pv}.dsc"), true);
        }
        sums.add_from_file(&buildinfo_file, &format!("{pva}.buildinfo"), true);
        sums.export_to_control(&mut changes);
        changes.remove("Checksums-Md5");
        if signsource {
            update_files_field(&mut changes, &sums, &format!("{pv}.dsc"));
        }
        update_files_field(&mut changes, &sums, &format!("{pva}.buildinfo"));
        control_save(&changes_file, &changes, CTRL_FILE_CHANGES);
    }
    if signchanges {
        signfile(&openpgp, &mut signkey, &format!("{pva}.changes"));
    }

    if !signreleased {
        warning("not signing UNRELEASED build; use --force-sign to override");
    }

    run_hook(opts, "done", true, &[], &vars);
    0
}

fn progname0(arg0: &str) -> String {
    arg0.rsplit('/').next().unwrap_or(arg0).to_string()
}

/// qx(getconf _NPROCESSORS_ONLN) → fallback _NPROC_ONLN → '1'.
fn getconf_nproc() -> String {
    let out = Command::new("getconf")
        .arg("_NPROCESSORS_ONLN")
        .stderr(Stdio::null())
        .output();
    let status_ok = out.as_ref().map(|o| o.status.success()).unwrap_or(false);
    let val = if status_ok {
        String::from_utf8_lossy(&out.unwrap().stdout).to_string()
    } else {
        let out2 = Command::new("getconf")
            .arg("_NPROC_ONLN")
            .stderr(Stdio::null())
            .output();
        if out2.as_ref().map(|o| o.status.success()).unwrap_or(false) {
            String::from_utf8_lossy(&out2.unwrap().stdout).to_string()
        } else {
            "1".to_string()
        }
    };
    // chomp — strip one trailing newline
    val.strip_suffix('\n').unwrap_or(&val).to_string()
}

fn bsd_glob_tilde(pattern: &str) -> String {
    if let Some(rest) = pattern.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return format!("{home}/{rest}");
        }
    }
    pattern.to_string()
}
