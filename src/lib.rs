#![forbid(unsafe_code)]
//! SigmaOS-dpkg-buildpackage: `dpkg-buildpackage`-compatible build
//! orchestrator. Runs the Debian source→binary pipeline:
//!   dpkg-source --before-build → debian/rules build →
//!   debian/rules binary(-arch/-indep) → artifact collection.
//!
//! Tools are resolved from PATH (`dpkg-source`, `make`, `dpkg-deb`,
//! `dpkg-genchanges`, `dpkg-parsechangelog`), falling back to
//! `sigmaos-*` equivalents when present.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildError {
    Io(String),
    ToolMissing(String),
    StepFailed { step: String, status: String },
    NoArtifacts,
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(m) => write!(f, "io: {}", m),
            Self::ToolMissing(m) => write!(f, "missing tool: {}", m),
            Self::StepFailed { step, status } => write!(f, "{} failed: {}", step, status),
            Self::NoArtifacts => write!(f, "build produced no artifacts"),
        }
    }
}
impl std::error::Error for BuildError {}
impl From<std::io::Error> for BuildError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildKind {
    /// Source package only (-S).
    SourceOnly,
    /// Binary packages only (-b).
    BinaryOnly,
    /// Architecture-independent only (-A).
    ArchAll,
    /// Architecture-dependent only (-B).
    ArchAny,
    /// Full: source + binary (default).
    Full,
}

#[derive(Debug, Clone)]
pub struct BuildOptions {
    pub kind: BuildKind,
    pub src_dir: PathBuf,
    pub out_dir: PathBuf,
    /// Skip Build-Depends verification.
    pub no_check_builddeps: bool,
    /// Include .buildinfo generation step.
    pub buildinfo: bool,
    /// Run lintian after build (if available).
    pub lintian: bool,
    /// Extra args appended to `make -f debian/rules`.
    pub make_args: Vec<String>,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            kind: BuildKind::Full,
            src_dir: PathBuf::from("."),
            out_dir: PathBuf::new(), // empty = parent of src_dir
            no_check_builddeps: false,
            buildinfo: true,
            lintian: false,
            make_args: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BuildResult {
    pub artifacts: Vec<PathBuf>,
    pub steps_run: Vec<String>,
}

/// dpkg-genchanges/dpkg-genbuildinfo `--build` spelling for a BuildKind.
fn build_type_arg(kind: BuildKind) -> &'static str {
    match kind {
        BuildKind::SourceOnly => "source",
        BuildKind::BinaryOnly => "binary",
        BuildKind::ArchAll => "all",
        BuildKind::ArchAny => "any",
        BuildKind::Full => "full",
    }
}

/// Run `tool --build=<type> -u <out_dir>` with cwd=src so the tool's
/// debian/control + debian/changelog defaults resolve. Missing tool →
/// warning step; present-but-failing → hard error (faithful to
/// dpkg-buildpackage, which requires .changes/.buildinfo).
fn run_changes_tool(
    name: &str,
    kind: BuildKind,
    out_dir: &Path,
    src: &Path,
    steps: &mut Vec<String>,
) -> Result<(), BuildError> {
    match resolve_tool(name) {
        Ok(tool) => {
            let bt = format!("--build={}", build_type_arg(kind));
            // dpkg-gen* short opts take joined values: -u<dir>.
            let udir = format!("-u{}", out_dir.to_string_lossy());
            let args = [bt.as_str(), udir.as_str()];
            run_step(&tool, &args, src, name, steps)
        }
        Err(_) => {
            steps.push(format!("{} (skipped: not installed)", name));
            Ok(())
        }
    }
}

/// `(name, version)` from the first debian/changelog entry line
/// `name (version) dist; ...` — used for the .changes filename.
fn changelog_head(src: &Path) -> Option<(String, String)> {
    let text = fs::read_to_string(src.join("debian/changelog")).ok()?;
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let (name, rest) = t.split_once(' ')?;
        let ver = rest.strip_prefix('(')?.split(')').next()?;
        if !name.is_empty() && !ver.is_empty() {
            return Some((name.to_string(), ver.to_string()));
        }
        return None;
    }
    None
}

/// Arch component of the .changes filename: "source"/"all" for those
/// kinds, else the arch parsed from the first `<n>_<v>_<arch>.deb`
/// (Debian names contain no underscores in name/version).
fn changes_arch(out_dir: &Path, kind: BuildKind) -> String {
    match kind {
        BuildKind::SourceOnly => return "source".into(),
        BuildKind::ArchAll => return "all".into(),
        _ => {}
    }
    if let Ok(rd) = fs::read_dir(out_dir) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if let Some(stem) = n.strip_suffix(".deb") {
                if let Some((_, arch)) = stem.rsplit_once('_') {
                    return arch.to_string();
                }
            }
        }
    }
    "all".into()
}

/// Run dpkg-genchanges like real dpkg-buildpackage: `--build=<type>
/// -u<dir> -O<out_dir>/<pkg>_<ver>_<arch>.changes` (the -O form is how
/// the real orchestrator places the file in the parent dir).
fn run_genchanges(
    kind: BuildKind,
    out_dir: &Path,
    src: &Path,
    steps: &mut Vec<String>,
) -> Result<(), BuildError> {
    match resolve_tool("dpkg-genchanges") {
        Ok(tool) => {
            let bt = format!("--build={}", build_type_arg(kind));
            let udir = format!("-u{}", out_dir.to_string_lossy());
            let fname = changelog_head(src)
                .map(|(p, v)| {
                    format!(
                        "{}/{}_{}_{}.changes",
                        out_dir.display(),
                        p,
                        v,
                        changes_arch(out_dir, kind)
                    )
                })
                .unwrap_or_else(|| format!("{}/upload.changes", out_dir.display()));
            let out = format!("-O{}", fname);
            let args = [bt.as_str(), udir.as_str(), out.as_str()];
            run_step(&tool, &args, src, "dpkg-genchanges", steps)
        }
        Err(_) => {
            steps.push("dpkg-genchanges (skipped: not installed)".into());
            Ok(())
        }
    }
}

/// Resolve a tool: prefer `name`, fall back to `sigmaos-name`.
fn resolve_tool(name: &str) -> Result<String, BuildError> {
    for cand in [name.to_string(), format!("sigmaos-{}", name)] {
        if Command::new("sh")
            .arg("-c")
            .arg(format!("command -v {}", cand))
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return Ok(cand);
        }
    }
    Err(BuildError::ToolMissing(name.to_string()))
}

fn run_step(
    tool: &str,
    args: &[&str],
    cwd: &Path,
    label: &str,
    steps: &mut Vec<String>,
) -> Result<(), BuildError> {
    let status = Command::new(tool)
        .args(args)
        .current_dir(cwd)
        .status()
        .map_err(|e| BuildError::Io(format!("spawn {}: {}", tool, e)))?;
    steps.push(format!("{} {}", tool, args.join(" ")));
    if !status.success() {
        return Err(BuildError::StepFailed {
            step: label.to_string(),
            status: status.to_string(),
        });
    }
    Ok(())
}

/// Parse Build-Depends* package names from debian/control (source stanza,
/// deb822 continuation-aware).
fn build_depends_names(control: &Path) -> Result<Vec<String>, BuildError> {
    let text = fs::read_to_string(control)?;
    // First stanza only.
    let stanza_text = text.split("\n\n").next().unwrap_or(&text);
    let mut fields: Vec<(String, String)> = Vec::new();
    let mut last: Option<usize> = None;
    for line in stanza_text.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(i) = last {
                fields[i].1.push(' ');
                fields[i].1.push_str(line.trim());
            }
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            fields.push((k.trim().to_string(), v.trim().to_string()));
            last = Some(fields.len() - 1);
        }
    }
    let mut names = Vec::new();
    for (k, v) in &fields {
        if k.starts_with("Build-Depends") {
            for rel in v.split(',') {
                let name = rel
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .split(':')
                    .next()
                    .unwrap_or("")
                    .trim_matches(|c| c == '(' || c == ')')
                    .trim();
                if !name.is_empty()
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "+-._".contains(c))
                {
                    names.push(name.to_string());
                }
            }
        }
    }
    Ok(names)
}

/// Check build deps via `dpkg-query -W -f='${Status}' pkg`.
fn check_build_deps(control: &Path) -> Result<Vec<String>, BuildError> {
    let names = build_depends_names(control)?;
    let mut missing = Vec::new();
    for n in names {
        let ok = Command::new("dpkg-query")
            .args(["-W", "-f=${db:Status-Status}", &n])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "installed")
            .unwrap_or(false);
        if !ok {
            missing.push(n);
        }
    }
    Ok(missing)
}

fn snapshot_dir(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    let n = p.file_name().unwrap_or_default().to_string_lossy();
                    n.ends_with(".deb")
                        || n.ends_with(".dsc")
                        || n.ends_with(".buildinfo")
                        || n.ends_with(".changes")
                        || n.contains(".orig.tar")
                        || n.contains(".debian.tar")
                        || n.contains(".tar.xz")
                        || n.contains(".tar.gz")
                        || n.contains(".tar.bz2")
                        || n.contains(".tar.lzma")
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Run the build. `src_dir` must contain debian/.
pub fn build(opts: &BuildOptions) -> Result<BuildResult, BuildError> {
    let src = opts
        .src_dir
        .canonicalize()
        .unwrap_or_else(|_| opts.src_dir.clone());
    let debian = src.join("debian");
    if !debian.is_dir() {
        return Err(BuildError::Io(format!(
            "{}: no debian/ directory",
            src.display()
        )));
    }
    let out_dir = if opts.out_dir.as_os_str().is_empty() {
        src.parent().unwrap_or(&src).to_path_buf()
    } else {
        opts.out_dir.clone()
    };
    fs::create_dir_all(&out_dir)?;

    let before = snapshot_dir(&out_dir);
    let mut steps = Vec::new();

    // Build-depends check (unless disabled).
    if !opts.no_check_builddeps {
        match check_build_deps(&debian.join("control")) {
            Ok(missing) if !missing.is_empty() => {
                eprintln!(
                    "dpkg-buildpackage: warning: missing build deps: {}",
                    missing.join(", ")
                );
            }
            _ => {}
        }
    }

    let dpkg_source = resolve_tool("dpkg-source")?;
    let make = resolve_tool("make").unwrap_or_else(|_| "make".to_string());

    // Source-only path.
    if opts.kind == BuildKind::SourceOnly {
        run_step(
            &dpkg_source,
            &["-b", "-us", "-uc", src.to_str().unwrap_or(".")],
            &out_dir,
            "dpkg-source -b",
            &mut steps,
        )?;
        run_genchanges(opts.kind, &out_dir, &src, &mut steps)?;
        return collect(&out_dir, before, steps);
    }

    // before-build hook (real dpkg-source supports it; failure tolerated
    // on trees without it).
    let _ = Command::new(&dpkg_source)
        .args(["--before-build", "."])
        .current_dir(&src)
        .status();
    steps.push("dpkg-source --before-build .".into());

    // Real dpkg-buildpackage builds the source package first when the
    // build type includes source (BUILD_FULL/-S/-g/-G), before rules.
    if opts.kind == BuildKind::Full {
        let _ = run_step(
            &dpkg_source,
            &["-b", "-us", "-uc", "."],
            &src,
            "dpkg-source -b",
            &mut steps,
        );
    }

    // rules targets
    let rules = src.join("debian/rules");
    if !rules.is_file() {
        return Err(BuildError::Io(format!(
            "{}: no debian/rules",
            src.display()
        )));
    }

    let targets: Vec<&str> = match opts.kind {
        BuildKind::BinaryOnly | BuildKind::Full => vec!["build", "binary"],
        BuildKind::ArchAll => vec!["build", "binary-indep"],
        BuildKind::ArchAny => vec!["build-arch", "binary-arch"],
        BuildKind::SourceOnly => unreachable!(),
    };
    for t in targets {
        let mut args: Vec<String> = vec!["-f".into(), "debian/rules".into(), t.into()];
        args.extend(opts.make_args.iter().cloned());
        let status = Command::new(&make)
            .args(&args)
            .current_dir(&src)
            .status()
            .map_err(|e| BuildError::Io(format!("spawn make: {}", e)))?;
        steps.push(format!("make -f debian/rules {}", t));
        if !status.success() {
            return Err(BuildError::StepFailed {
                step: format!("debian/rules {}", t),
                status: status.to_string(),
            });
        }
    }

    // .buildinfo for binary builds (dpkg-buildpackage step; real
    // dpkg-genbuildinfo, or sigmaos-dpkg-genbuildinfo when present).
    if opts.buildinfo && opts.kind != BuildKind::SourceOnly {
        run_changes_tool("dpkg-genbuildinfo", opts.kind, &out_dir, &src, &mut steps)?;
    }

    // .changes covering the whole upload (source + binary per kind).
    run_genchanges(opts.kind, &out_dir, &src, &mut steps)?;

    // lintian
    if opts.lintian {
        if let Ok(lint) = resolve_tool("lintian") {
            let status = Command::new(&lint)
                .arg(&src)
                .current_dir(&src)
                .status()
                .unwrap_or_else(|_| std::process::ExitStatus::default());
            steps.push(format!("lintian {}", src.display()));
            let _ = status; // lintian findings don't fail the build
        }
    }

    collect(&out_dir, before, steps)
}

fn collect(
    out_dir: &Path,
    before: Vec<PathBuf>,
    steps: Vec<String>,
) -> Result<BuildResult, BuildError> {
    let after = snapshot_dir(out_dir);
    let mut artifacts: Vec<PathBuf> = after.into_iter().filter(|p| !before.contains(p)).collect();
    artifacts.sort();
    if artifacts.is_empty() {
        return Err(BuildError::NoArtifacts);
    }
    Ok(BuildResult {
        artifacts,
        steps_run: steps,
    })
}

/// Dry-run: print the command plan without executing.
pub fn plan(opts: &BuildOptions) -> Vec<String> {
    let mut v = Vec::new();
    v.push(format!("cd {}", opts.src_dir.display()));
    v.push("dpkg-source --before-build .".into());
    let rules = opts.src_dir.join("debian/rules");
    let _ = rules;
    let targets: Vec<&str> = match opts.kind {
        BuildKind::SourceOnly => {
            v.push("dpkg-source -b -us -uc .".into());
            v.push("dpkg-genchanges --build=source -u .. -O../<pkg>_<ver>_source.changes".into());
            return v;
        }
        BuildKind::BinaryOnly | BuildKind::Full => vec!["build", "binary"],
        BuildKind::ArchAll => vec!["build", "binary-indep"],
        BuildKind::ArchAny => vec!["build-arch", "binary-arch"],
    };
    // Real dpkg-buildpackage builds source artifacts first for full builds.
    if opts.kind == BuildKind::Full {
        v.push("dpkg-source -b -us -uc .".into());
    }
    for t in targets {
        v.push(format!("make -f debian/rules {}", t));
    }
    if opts.buildinfo {
        v.push("dpkg-genbuildinfo --build=<type> -u ..".into());
    }
    v.push("dpkg-genchanges --build=<type> -u .. -O../<pkg>_<ver>_<arch>.changes".into());
    v.push("collect ../*.deb ../*.dsc ../*.changes ../*.buildinfo".into());
    v
}

#[allow(dead_code)]
fn _mtime_unused() -> Option<SystemTime> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrange_plan_act_plan_assert_steps() {
        let opts = BuildOptions {
            kind: BuildKind::Full,
            ..Default::default()
        };
        let p = plan(&opts);
        assert!(p.iter().any(|s| s.contains("build")));
        assert!(p.iter().any(|s| s.contains("binary")));
        assert!(p.iter().any(|s| s.contains("dpkg-source -b")));
    }

    #[test]
    fn arrange_src_only_act_plan_assert_no_make() {
        let opts = BuildOptions {
            kind: BuildKind::SourceOnly,
            ..Default::default()
        };
        let p = plan(&opts);
        assert_eq!(p.len(), 4); // cd + before-build + dpkg-source + genchanges
        assert!(p[2].contains("dpkg-source -b"));
        assert!(p[3].contains("dpkg-genchanges --build=source"));
    }

    #[test]
    fn arrange_deps_act_parse_assert_names() {
        let dir = std::env::temp_dir().join(format!("bp-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let c = dir.join("control");
        fs::write(
            &c,
            "Source: x\nBuild-Depends: debhelper (>= 13),\n cmake, pkg-config\n\nPackage: x\nArchitecture: all\nDescription: x\n y\n",
        )
        .unwrap();
        let names = build_depends_names(&c).unwrap();
        assert!(names.contains(&"debhelper".to_string()));
        assert!(names.contains(&"cmake".to_string()));
        assert!(names.contains(&"pkg-config".to_string()));
        assert!(!names.contains(&"x".to_string()));
        let _ = fs::remove_dir_all(&dir);
    }
}
