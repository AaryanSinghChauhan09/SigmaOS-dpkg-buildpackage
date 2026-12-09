#![forbid(unsafe_code)]
//! dpkg-buildpackage — orchestrate Debian source→binary builds.

use sigmaos_dpkg_buildpackage::{plan, BuildKind, BuildOptions};
use std::path::PathBuf;
use std::process::ExitCode;

fn usage() -> ! {
    eprintln!("usage: dpkg-buildpackage [-b|-S|-A|-B] [-us|-uc] [--no-check-builddeps]");
    eprintln!("                     [--no-buildinfo] [--lintian] [-C dir] [-d dist]");
    eprintln!("                     [--dry-run] [src-dir]");
    std::process::exit(2);
}

fn main() -> ExitCode {
    let mut opts = BuildOptions::default();
    let mut dry_run = false;
    let mut args = std::env::args().skip(1).peekable();
    while let Some(a) = args.next() {
        match a.as_str() {
            "-b" => opts.kind = BuildKind::BinaryOnly,
            "-S" => opts.kind = BuildKind::SourceOnly,
            "-A" => opts.kind = BuildKind::ArchAll,
            "-B" => opts.kind = BuildKind::ArchAny,
            "-us" | "-uc" => {} // signing not supported; accepted for compat
            "--no-check-builddeps" => opts.no_check_builddeps = true,
            "--no-buildinfo" => opts.buildinfo = false,
            "--lintian" => opts.lintian = true,
            "--dry-run" => dry_run = true,
            "-C" => opts.src_dir = PathBuf::from(args.next().unwrap_or_else(|| usage())),
            "-d" => {
                let _ = args.next(); // distribution override: pass via env not impl
            }
            "-h" | "--help" => usage(),
            s if s.starts_with('-') => usage(),
            s => opts.src_dir = PathBuf::from(s),
        }
    }
    // Default (no -b/-S/-A/-B) is Full — already default.

    if dry_run {
        for s in plan(&opts) {
            println!("{}", s);
        }
        return ExitCode::SUCCESS;
    }

    match sigmaos_dpkg_buildpackage::build(&opts) {
        Ok(r) => {
            println!("# build complete:");
            for a in &r.artifacts {
                println!("{}", a.display());
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("dpkg-buildpackage: {}", e);
            ExitCode::FAILURE
        }
    }
}
