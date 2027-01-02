#![forbid(unsafe_code)]

//! dpkg-buildpackage — faithful port of the reference CLI.
//!
//! The `while (@ARGV)` elsif chain mirrors the perl regex order
//! exactly; config-file options are unshifted before CLI args.

use std::ffi::OsString;
use std::process::ExitCode;

use sigmaos_dpkg_buildpackage::{
    find_command, is_hook_name, load_buildpackage_conf, run, set_build_type,
    set_build_type_from_options, vendor_update_buildopts, BuildOptions, Opts, BUILD_ARCH_DEP,
    BUILD_ARCH_INDEP, BUILD_BINARY, BUILD_FULL, BUILD_SOURCE, PROGVERSION,
};
use sigmaos_dpkg_shlibs as dp;

const USAGE: &str = r#"Usage: %s [<option>…]

Options:
      --build=<type>[,…]    specify the build <type>: full, source, binary,
                                any, all (default is 'full').
  -F, --build=full            normal full build (source and binary; default).
  -g, --build=source,all      source and arch-indep build.
  -G, --build=source,any      source and arch-specific build.
  -b, --build=binary          binary-only, no source files.
  -B, --build=any             binary-only, only arch-specific files.
  -A, --build=all             binary-only, only arch-indep files.
  -S, --build=source          source-only, no binary files.
  -nc, --no-pre-clean         do not pre clean source tree (implies -b).
      --pre-clean             pre clean source tree (default).
      --no-post-clean         do not post clean source tree (default).
  -tc, --post-clean           post clean source tree.
      --sanitize-env          sanitize the build environment.
  -D, --check-builddeps       check build dependencies and conflicts (default).
  -d, --no-check-builddeps    do not check build dependencies and conflicts.
      --ignore-builtin-builddeps
                              do not check builtin build dependencies.
  -P, --build-profiles=<profiles>
                              assume comma-separated build <profiles> as active.
      --rules-requires-root   assume legacy Rules-Requires-Root field value.
  -R, --rules-file=<rules>    rules file to execute (default is debian/rules).
  -T, --rules-target=<target> call debian/rules <target>.
      --as-root               ensure -T calls the target with root rights.
  -j, --jobs[=<jobs>|auto]    jobs to run simultaneously (passed to <rules>),
                                (default; default is auto, opt-in mode).
  -J, --jobs-try[=<jobs>|auto]
                              alias for -j, --jobs.
      --jobs-force[=<jobs>|auto]
                              jobs to run simultaneously (passed to <rules>),
                                (default is auto, forced mode).
  -r, --root-command=<command>
                              command to gain root rights (default is fakeroot).
      --check-command=<command>
                              command to check the .changes file (no default).
      --check-option=<opt>    pass <opt> to check <command>.
      --hook-<name>=<command> set <command> as the hook <name>, known hooks:
                                preinit init preclean source build binary
                                buildinfo changes postclean check sign done
      --buildinfo-file=<file> set the .buildinfo filename to generate.
      --buildinfo-option=<opt>
                              pass option <opt> to dpkg-genbuildinfo.
      --changes-file=<file>   set the .changes filename to generate.
      --sign-backend=<backend>
                              OpenPGP backend to use to sign
                                (default is auto).
  -p, --sign-command=<command>
                              command to sign .dsc and/or .changes files
                                (default is gpg).
      --sign-keyfile=<file>   the key file to use for signing.
  -k, --sign-keyid=<keyid>    the key id to use for signing.
      --sign-key=<keyid>      alias for -k, --sign-keyid.
  -ap, --sign-pause           add pause before starting signature process.
  -us, --unsigned-source      unsigned source package.
  -ui, --unsigned-buildinfo   unsigned .buildinfo file.
  -uc, --unsigned-changes     unsigned .buildinfo and .changes file.
      --no-sign               do not sign any file.
      --force-sign            force signing the resulting files.
      --admindir=<directory>  change the administrative directory.
  -?, --help                  show this help message.
      --version               show the version.

Options passed to dpkg-architecture:
  -a, --host-arch <arch>      set the host Debian architecture.
  -t, --host-type <type>      set the host GNU system type.
      --target-arch <arch>    set the target Debian architecture.
      --target-type <type>    set the target GNU system type.

Options passed to dpkg-genchanges:
  -si                         source includes orig, if new upstream (default).
  -sa                         source includes orig, always.
  -sd                         source is diff and .dsc only.
  -v<version>                 changes since version <version>.
  -m, --source-by=<maint>     maintainer for this source or build is <maint>.
      --build-by=<maint>      ditto.
  -e, --release-by=<maint>    maintainer for this change or release is <maint>.
      --changed-by=<maint>    ditto.
  -C<descfile>                changes are described in <descfile>.
      --changes-option=<opt>  pass option <opt> to dpkg-genchanges.

Options passed to dpkg-source:
  -sn                         force Debian native source format.
  -s[sAkurKUR]                see dpkg-source for explanation.
  -z, --compression-level=<level>
                              compression level to use for source.
  -Z, --compression=<compressor>
                              compression to use for source (gz|xz|bzip2|lzma).
  -i, --diff-ignore[=<regex>] ignore diffs of files matching <regex>.
  -I, --tar-ignore[=<pattern>]
                              filter out files when building tarballs.
      --source-option=<opt>   pass option <opt> to dpkg-source.
"#;

fn showversion(prog: &str) {
    print!("Debian {prog} version {PROGVERSION}.\n\nThis is free software; see the GNU General Public License version 2 or\nlater for copying conditions. There is NO warranty.\n");
}

fn progname0(arg0: &OsString) -> String {
    let s = arg0.to_string_lossy();
    s.rsplit('/').next().unwrap_or(&s).to_string()
}

fn usageerr(prog: &str, msg: &str) -> ! {
    dp::errormsg(msg);
    eprintln!();
    eprintln!("Use --help for program usage information.");
    let _ = prog;
    std::process::exit(2);
}

fn warning(prog: &str, fmt: &str, args: &[&str]) {
    let _ = prog;
    dp::warningf(fmt, args);
}

fn perl_split_comma(s: &str) -> Vec<String> {
    if s.is_empty() {
        Vec::new()
    } else {
        s.split(',').map(|x| x.to_string()).collect()
    }
}

fn perl_split_space(s: &str) -> Vec<String> {
    s.split_whitespace().map(|x| x.to_string()).collect()
}

fn main() -> ExitCode {
    let argv: Vec<OsString> = std::env::args_os().collect();
    let prog0_os = argv
        .first()
        .cloned()
        .unwrap_or_else(|| OsString::from("dpkg-buildpackage"));
    let prog0 = prog0_os.to_string_lossy().into_owned();
    let prog = progname0(&prog0_os);
    dp::set_progname(&prog);

    // Dpkg::Conf->load_config('buildpackage.conf') — options unshifted
    // onto @ARGV before the parse loop.
    let conf_opts = load_buildpackage_conf();

    // Dpkg::BuildOptions->new() + update-buildopts vendor hook, then
    // the nocheck/check_command pre-clear — all before @ARGV parsing.
    let mut build_opts = BuildOptions::new();
    vendor_update_buildopts(&mut build_opts);

    let mut opts = Opts {
        prog0: prog0.clone(),
        ..Opts::default()
    };
    if build_opts.has("nocheck") {
        opts.check_command = None;
    } else if let Some(c) = opts.check_command.clone() {
        if !find_command(&c).is_some() {
            opts.check_command = None;
        }
    }

    // argv = conf_opts ++ original argv[1..]
    let mut args: Vec<String> = conf_opts;
    for a in argv.iter().skip(1) {
        args.push(a.to_string_lossy().into_owned());
    }

    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].clone();
        i += 1;
        let a = arg.as_str();
        // The perl elsif chain — first match wins.
        if a == "--help" || a == "-?" {
            print!("{}", USAGE.replace("%s", &prog));
            // usage() prints via printf — trailing newline already in text
            return ExitCode::SUCCESS;
        } else if a == "--version" {
            showversion(&prog);
            return ExitCode::SUCCESS;
        } else if a == "--admindir" {
            opts.admindir = args.get(i).cloned();
            if i < args.len() {
                i += 1;
            }
        } else if let Some(v) = a.strip_prefix("--admindir=") {
            opts.admindir = Some(v.to_string());
        } else if let Some(v) = a.strip_prefix("--source-option=") {
            opts.source_opts.push(v.to_string());
        } else if let Some(v) = a.strip_prefix("--buildinfo-file=") {
            opts.buildinfo_file = Some(v.to_string());
            if v.is_empty() {
                usageerr(&prog, "missing .buildinfo filename");
            }
        } else if let Some(v) = a.strip_prefix("--buildinfo-option=") {
            if let Some(rest) = v.strip_prefix("-O") {
                warning(
                    &prog,
                    "passing %s via %s is not supported; please use %s instead",
                    &["-O", "--buildinfo-option", "--buildinfo-file"],
                );
                opts.buildinfo_file = Some(rest.to_string());
            } else {
                opts.buildinfo_opts.push(v.to_string());
            }
        } else if let Some(v) = a.strip_prefix("--changes-file=") {
            opts.changes_file = Some(v.to_string());
            if v.is_empty() {
                usageerr(&prog, "missing .changes filename");
            }
        } else if let Some(v) = a.strip_prefix("--changes-option=") {
            if let Some(rest) = v.strip_prefix("-O") {
                warning(
                    &prog,
                    "passing %s via %s is not supported; please use %s instead",
                    &["-O", "--changes-option", "--changes-file"],
                );
                opts.changes_file = Some(rest.to_string());
            } else {
                opts.changes_opts.push(v.to_string());
            }
        } else if a == "--jobs" || a == "--jobs-try" {
            opts.parallel = Some(String::new());
            opts.parallel_force = false;
        } else if jobs_eq(a).is_some() {
            opts.parallel = Some(jobs_eq(a).unwrap());
            opts.parallel_force = false;
        } else if let Some(v) = jobs_force(a) {
            opts.parallel = Some(v);
            opts.parallel_force = true;
        } else if let Some(v) = root_command(a) {
            opts.rootcommand = perl_split_space(&v);
        } else if let Some(v) = a.strip_prefix("--check-command=") {
            opts.check_command = Some(v.to_string());
        } else if let Some(v) = a.strip_prefix("--check-option=") {
            opts.check_opts.push(v.to_string());
        } else if let Some((name, cmd)) = hook_arg(a) {
            if !is_hook_name(&name) {
                usageerr(&prog, &format!("unknown hook name {name}"));
            }
            // $hook_cmd always defined here (= form)
            opts.hooks.insert(name, cmd);
        } else if a.starts_with("--buildinfo-id=") {
            warning(
                &prog,
                "%s is deprecated; it is without effect",
                &["--buildinfo-id"],
            );
        } else if let Some(v) = a.strip_prefix("--sign-backend=") {
            opts.signbackend = Some(v.to_string());
        } else if let Some(v) = sign_command(a) {
            opts.signcommand = Some(v);
        } else if let Some(v) = a.strip_prefix("--sign-keyfile=") {
            opts.signkeyfile = Some(v.to_string());
        } else if let Some(v) = sign_keyid(a) {
            opts.signkeyid = Some(v);
        } else if a == "--check-builddeps" {
            opts.checkbuilddep = true;
        } else if a == "--no-check-builddeps" {
            opts.checkbuilddep = false;
        } else if a == "-d" || a == "-D" {
            opts.checkbuilddep = a == "-D";
        } else if a == "--ignore-builtin-builddeps" {
            opts.check_builtin_builddep = false;
        } else if a == "-sgpg" || a == "-spgp" {
            warning(
                &prog,
                "-s%s is deprecated; always using gpg style interface",
                &[&a[2..]],
            );
        } else if a == "--force-sign" {
            opts.signforce = true;
        } else if a == "--no-sign" {
            opts.signforce = false;
            opts.signsource = false;
            opts.signbuildinfo = false;
            opts.signchanges = false;
        } else if a == "-us" || a == "--unsigned-source" {
            opts.signsource = false;
        } else if a == "-ui" || a == "--unsigned-buildinfo" {
            opts.signbuildinfo = false;
        } else if a == "-uc" || a == "--unsigned-changes" {
            opts.signbuildinfo = false;
            opts.signchanges = false;
        } else if a == "-ap" || a == "--sign-pausa" {
            opts.signpause = true;
        } else if a == "-a" || a == "--host-arch" {
            opts.host_arch = args.get(i).cloned().unwrap_or_default();
            if i < args.len() {
                i += 1;
            }
        } else if let Some(v) = host_arch_eq(a) {
            opts.host_arch = v;
        } else if let Some(v) = build_profiles_arg(a) {
            opts.build_profiles = perl_split_comma(&v);
        } else if is_si(a) {
            opts.changes_opts.push(a.to_string());
        } else if is_compression_arg(a) || is_diff_tar_ignore(a) || is_source_opt(a) {
            opts.source_opts.push(a.to_string());
        } else if a == "-tc" || a == "--post-clean" {
            opts.postclean = true;
        } else if a == "--no-post-clean" {
            opts.postclean = false;
        } else if a == "--sanitize-env" {
            opts.sanitize_env = true;
        } else if a == "-t" || a == "--host-type" {
            opts.host_type = args.get(i).cloned().unwrap_or_default();
            if i < args.len() {
                i += 1;
            }
        } else if let Some(v) = host_type_eq(a) {
            opts.host_type = v;
        } else if a == "--target-arch" {
            opts.target_arch = args.get(i).cloned().unwrap_or_default();
            if i < args.len() {
                i += 1;
            }
        } else if let Some(v) = a.strip_prefix("--target-arch=") {
            opts.target_arch = v.to_string();
        } else if a == "--target-type" {
            opts.target_type = args.get(i).cloned().unwrap_or_default();
            if i < args.len() {
                i += 1;
            }
        } else if let Some(v) = a.strip_prefix("--target-type=") {
            opts.target_type = v.to_string();
        } else if a == "--target" || a == "--rules-target" || a == "-T" {
            // shift @ARGV — undef warns in perl; replicate warning.
            match args.get(i) {
                Some(v) => {
                    opts.call_target.extend(perl_split_comma(v));
                    i += 1;
                }
                None => {
                    dp::perl_warn(
                        "Use of uninitialized value within @ARGV in split",
                        &prog0,
                        386,
                    );
                }
            }
        } else if let Some(v) = target_eq(a) {
            opts.call_target.extend(perl_split_comma(&v));
        } else if a == "--rules-requires-root" {
            opts.rrr_override = Some("binary-targets".to_string());
        } else if a == "--as-root" {
            opts.call_target_as_root = true;
        } else if a == "--pre-clean" {
            opts.preclean = true;
        } else if a == "-nc" || a == "--no-pre-clean" {
            opts.preclean = false;
        } else if let Some(v) = a.strip_prefix("--build=") {
            set_build_type_from_options(v, a);
        } else if a == "-b" {
            set_build_type(BUILD_BINARY, a);
        } else if a == "-B" {
            set_build_type(BUILD_ARCH_DEP, a);
        } else if a == "-A" {
            set_build_type(BUILD_ARCH_INDEP, a);
        } else if a == "-S" {
            set_build_type(BUILD_SOURCE, a);
        } else if a == "-G" {
            set_build_type(BUILD_SOURCE | BUILD_ARCH_DEP, a);
        } else if a == "-g" {
            set_build_type(BUILD_SOURCE | BUILD_ARCH_INDEP, a);
        } else if a == "-F" {
            set_build_type(BUILD_FULL, a);
        } else if let Some(v) = a.strip_prefix("-v") {
            if a.len() >= 2 && a.starts_with("-v") {
                opts.since = Some(v.to_string());
            }
        } else if let Some(v) = maint_arg(a) {
            opts.maint = Some(v);
        } else if let Some(v) = changedby_arg(a) {
            opts.changedby = Some(v);
        } else if let Some(v) = a.strip_prefix("-C") {
            if a.len() >= 2 {
                opts.desc = Some(v.to_string());
            }
        } else if a == "-E" || a == "-W" {
            warning(&prog, "%s is deprecated; it is without effect", &[a]);
        } else if let Some(v) = rules_file_arg(a) {
            opts.debian_rules = perl_split_space(&v);
        } else {
            usageerr(&prog, &format!("unknown option or argument {a}"));
        }
    }

    let rc = run(&mut opts, &mut build_opts);
    ExitCode::from(rc.min(255) as u8)
}

// ---- per-arm matchers mirroring the perl regexes ----

/// `^(?:-[jJ]|--jobs(?:-try)?=)(\d*|auto)$`
fn jobs_eq(a: &str) -> Option<String> {
    if let Some(rest) = a.strip_prefix("-j") {
        if rest.is_empty() || rest == "auto" || rest.chars().all(|c| c.is_ascii_digit()) {
            return Some(rest.to_string());
        }
        return None;
    }
    if let Some(rest) = a.strip_prefix("-J") {
        if rest.is_empty() || rest == "auto" || rest.chars().all(|c| c.is_ascii_digit()) {
            return Some(rest.to_string());
        }
        return None;
    }
    for p in ["--jobs=", "--jobs-try="] {
        if let Some(rest) = a.strip_prefix(p) {
            if rest.is_empty() || rest == "auto" || rest.chars().all(|c| c.is_ascii_digit()) {
                return Some(rest.to_string());
            }
            return None;
        }
    }
    None
}

/// `^--jobs-force(?:=(\d*|auto))?$`
fn jobs_force(a: &str) -> Option<String> {
    if a == "--jobs-force" {
        return Some(String::new());
    }
    if let Some(rest) = a.strip_prefix("--jobs-force=") {
        if rest.is_empty() || rest == "auto" || rest.chars().all(|c| c.is_ascii_digit()) {
            return Some(rest.to_string());
        }
        return None; // falls through to unknown option
    }
    None
}

/// `^(?:-r|--root-command=)(.*)$`
fn root_command(a: &str) -> Option<String> {
    if let Some(rest) = a.strip_prefix("--root-command=") {
        return Some(rest.to_string());
    }
    if let Some(rest) = a.strip_prefix("-r") {
        // -r alone → '' ; -rX → X. But "-root-command=..." would also
        // match -r prefix! perl regex `-r(.*)` is unanchored-after —
        // "-root-command=x" → $1="oot-command=x". Faithful.
        return Some(rest.to_string());
    }
    None
}

/// `^--hook-([^=]+)=(.*)$`
fn hook_arg(a: &str) -> Option<(String, String)> {
    let rest = a.strip_prefix("--hook-")?;
    let (name, cmd) = rest.split_once('=')?;
    if name.is_empty() {
        return None;
    }
    Some((name.to_string(), cmd.to_string()))
}

/// `^(?:-p|--sign-command=)(.*)$`
fn sign_command(a: &str) -> Option<String> {
    if let Some(rest) = a.strip_prefix("--sign-command=") {
        return Some(rest.to_string());
    }
    if let Some(rest) = a.strip_prefix("-p") {
        return Some(rest.to_string());
    }
    None
}

/// `^(?:-k|--sign-keyid=|--sign-key=)(.*)$`
fn sign_keyid(a: &str) -> Option<String> {
    for p in ["--sign-keyid=", "--sign-key="] {
        if let Some(rest) = a.strip_prefix(p) {
            return Some(rest.to_string());
        }
    }
    if let Some(rest) = a.strip_prefix("-k") {
        return Some(rest.to_string());
    }
    None
}

/// `^-a(.*)$ or /^--host-arch=(.*)$` (bare -a/--host-arch handled earlier)
fn host_arch_eq(a: &str) -> Option<String> {
    if let Some(rest) = a.strip_prefix("--host-arch=") {
        return Some(rest.to_string());
    }
    if a.starts_with("-a") && a != "-a" {
        return Some(a[2..].to_string());
    }
    None
}

/// `^-P(.*)$ or /^--build-profiles=(.*)$`
fn build_profiles_arg(a: &str) -> Option<String> {
    if let Some(rest) = a.strip_prefix("--build-profiles=") {
        return Some(rest.to_string());
    }
    if let Some(rest) = a.strip_prefix("-P") {
        return Some(rest.to_string());
    }
    None
}

/// `^-s[iad]$`
fn is_si(a: &str) -> bool {
    matches!(a, "-si" | "-sa" | "-sd")
}

/// `^--(?:compression-level|compression)=.+$`
fn is_compression_arg(a: &str) -> bool {
    (a.starts_with("--compression-level=") && a.len() > "--compression-level=".len())
        || (a.starts_with("--compression=") && a.len() > "--compression=".len())
}

/// `^--(?:diff-ignore|tar-ignore)(?:=.+)?$`
fn is_diff_tar_ignore(a: &str) -> bool {
    if a == "--diff-ignore" || a == "--tar-ignore" {
        return true;
    }
    (a.starts_with("--diff-ignore=") && a.len() > "--diff-ignore=".len())
        || (a.starts_with("--tar-ignore=") && a.len() > "--tar-ignore=".len())
}

/// `^-(?:s[nsAkurKUR]|[zZ].*|i.*|I.*)$`
fn is_source_opt(a: &str) -> bool {
    let b = a.as_bytes();
    if b.len() < 2 || b[0] != b'-' {
        return false;
    }
    match b[1] {
        b's' => {
            b.len() >= 3
                && matches!(
                    b[2],
                    b'n' | b's' | b'A' | b'k' | b'u' | b'r' | b'K' | b'U' | b'R'
                )
        }
        b'z' | b'Z' | b'i' | b'I' => true,
        _ => false,
    }
}

/// `^-t(.*)$ or /^--host-type=(.*)$` (bare handled earlier)
fn host_type_eq(a: &str) -> Option<String> {
    if let Some(rest) = a.strip_prefix("--host-type=") {
        return Some(rest.to_string());
    }
    if a.starts_with("-t") && a != "-t" {
        return Some(a[2..].to_string());
    }
    None
}

/// `^(?:--target=|--rules-target=|-T)(.+)$`
fn target_eq(a: &str) -> Option<String> {
    for p in ["--target=", "--rules-target="] {
        if let Some(rest) = a.strip_prefix(p) {
            if !rest.is_empty() {
                return Some(rest.to_string());
            }
            return None;
        }
    }
    if let Some(rest) = a.strip_prefix("-T") {
        if !rest.is_empty() {
            return Some(rest.to_string());
        }
    }
    None
}

/// `^-m(.*)$ or /^--(?:source|build)-by=(.*)$`
fn maint_arg(a: &str) -> Option<String> {
    if let Some(rest) = a.strip_prefix("--source-by=") {
        return Some(rest.to_string());
    }
    if let Some(rest) = a.strip_prefix("--build-by=") {
        return Some(rest.to_string());
    }
    if let Some(rest) = a.strip_prefix("-m") {
        return Some(rest.to_string());
    }
    None
}

/// `^-e(.*)$ or /^--(?:changed|release)-by=(.*)$`
fn changedby_arg(a: &str) -> Option<String> {
    for p in ["--changed-by=", "--release-by="] {
        if let Some(rest) = a.strip_prefix(p) {
            return Some(rest.to_string());
        }
    }
    if let Some(rest) = a.strip_prefix("-e") {
        return Some(rest.to_string());
    }
    None
}

/// `^-R(.*)$ or /^--rules-file=(.*)$`
fn rules_file_arg(a: &str) -> Option<String> {
    if let Some(rest) = a.strip_prefix("--rules-file=") {
        return Some(rest.to_string());
    }
    if let Some(rest) = a.strip_prefix("-R") {
        return Some(rest.to_string());
    }
    None
}

// silence unused-const warnings for build-type constants referenced
// only via set_build_type in lib
#[allow(dead_code)]
const _: () = {
    let _ = (
        BUILD_FULL,
        BUILD_SOURCE,
        BUILD_BINARY,
        BUILD_ARCH_DEP,
        BUILD_ARCH_INDEP,
    );
};
