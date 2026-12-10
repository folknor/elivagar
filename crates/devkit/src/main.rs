//! `elivagar-devkit` - the plain (unmeasured) tilegen run and the world ocean
//! artifact build, in-tree.
//!
//! Ported from brokkr's `brokkr tilegen` (run mode) and `brokkr ocean-build`.
//! brokkr builds the product and hands a launcher for it in
//! `BROKKR_WITH_EXE`, which starts elivagar with cargo's environment for it
//! and passes arguments through. devkit only executes that path: the
//! archive is named from its own provenance, so nothing here needs the raw
//! binary (`BROKKR_WITH_ARTIFACT`). Each subcommand is a brokkr program of
//! its own name (`brokkr.d/programs.toml`), and the two that need elivagar
//! declare it as their peer:
//!
//! ```text
//! brokkr run tilegen --dataset denmark --variant locations
//! brokkr run ocean-build
//! brokkr run archive --dataset denmark --variant locations
//! brokkr run list [--dataset D] [--variant V]
//! brokkr run clean [--dry-run] [--archives --keep N]
//! ```
//!
//! tilegen names the admitted archive by the commit its provenance says
//! built it, so `--with-commit X` files X's output under X. Admission prunes
//! the group to `TILEGEN_RETENTION` and names every archive it evicts; a dry
//! run names them beforehand, and `list` marks the next to go.
//!
//! Measured modes stay in brokkr: brokkr benches only measure.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use clap::{Parser, Subcommand};

use elivagar_devkit::archive_store::{self, ArchiveKey, ArchiveStore};
use elivagar_devkit::clean::{self, CleanOpts};
use elivagar_devkit::config::{self, Paths};
use elivagar_devkit::tilegen::{self, DEFAULT_TILEGEN};
use elivagar_devkit::{DevError, git};

#[derive(Parser)]
#[command(
    name = "elivagar-devkit",
    about = "tilegen, ocean-build, archive resolution and clean for elivagar"
)]
struct Cli {
    /// Host section of brokkr.toml to resolve paths from (default: the kernel
    /// hostname)
    #[arg(long, global = true)]
    host: Option<String>,

    /// elivagar executable or launcher (otherwise BROKKR_WITH_EXE, set by the
    /// `brokkr run tilegen` and `ocean-build` programs). Never builds one.
    #[arg(long, global = true)]
    elivagar: Option<PathBuf>,

    /// Validate config and path resolution and print the argv, without
    /// running; for `clean`, name what would go and remove nothing
    #[arg(long, global = true)]
    dry_run: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the full pipeline under a [<host>.tilegen.<block>] and admit the
    /// archive into the store as <dataset>-<variant>-<commit>.pmtiles
    Tilegen {
        /// Dataset name from brokkr.toml
        #[arg(long, default_value = "denmark")]
        dataset: String,
        /// PBF variant (e.g. raw, indexed, locations)
        #[arg(long, default_value = "raw")]
        variant: String,
        /// Tilegen block of the host to run under
        #[arg(long, default_value = DEFAULT_TILEGEN)]
        tilegen: String,
        /// Resume from a checkpoint of a previous run
        #[arg(long, value_parser = ["ocean", "sort", "assemble"])]
        skip_to: Option<String>,
    },
    /// Build the world ocean artifact from [<host>.tilegen.default].ocean
    #[command(name = "ocean-build")]
    OceanBuild,
    /// Print the path of a stored archive, for `elivagar inspect|diag|svg|verify`
    Archive {
        /// Dataset name from brokkr.toml
        #[arg(long, default_value = "denmark")]
        dataset: String,
        /// PBF variant the archive was built from
        #[arg(long, default_value = "raw")]
        variant: String,
        /// Revision whose archive to pick (default: HEAD)
        #[arg(long, conflicts_with = "file")]
        commit: Option<String>,
        /// An explicit archive outside the store, e.g. the world ocean artifact
        #[arg(long)]
        file: Option<String>,
    },
    /// List stored archives per configured (dataset, variant), newest first,
    /// marking the one the next tilegen of a full group evicts and those
    /// whose commit is not in HEAD's history
    List {
        /// Only this dataset
        #[arg(long)]
        dataset: Option<String>,
        /// Only this variant
        #[arg(long)]
        variant: Option<String>,
    },
    /// Remove tilegen_tmp, corpus calibrands and stale corpus-sort spill
    /// dirs; with --archives, prune the archive store. Host scratch is left
    /// to `brokkr clean`.
    Clean {
        /// Prune stored archives, keeping the newest --keep per (dataset,
        /// variant)
        #[arg(long)]
        archives: bool,
        /// Archives to keep per (dataset, variant) with --archives (default
        /// 2: the current build plus one comparand)
        #[arg(long, default_value_t = 2, requires = "archives")]
        keep: usize,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match &cli.command {
        Command::Tilegen {
            dataset,
            variant,
            tilegen,
            skip_to,
        } => run_tilegen(&cli, dataset, variant, tilegen, skip_to.as_deref()),
        Command::OceanBuild => run_ocean_build(&cli),
        Command::Archive {
            dataset,
            variant,
            commit,
            file,
        } => run_archive(&cli, dataset, variant, commit.as_deref(), file.as_deref()),
        Command::List { dataset, variant } => {
            run_list(&cli, dataset.as_deref(), variant.as_deref())
        }
        Command::Clean { archives, keep } => run_clean(&cli, *archives, *keep),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(DevError::ExitCode(code)) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(e) => {
            emit("[error]   ", &e.to_string());
            ExitCode::FAILURE
        }
    }
}

/// brokkr's tagged line format: the tag padded to a 10-column field, stdout.
fn emit(prefix: &str, msg: &str) {
    use std::io::Write;
    let mut out = String::new();
    for line in msg.lines() {
        out.push_str(prefix);
        out.push_str(line);
        out.push('\n');
    }
    let mut stdout = std::io::stdout().lock();
    drop(stdout.write_all(out.as_bytes()));
    drop(stdout.flush());
}

fn run_msg(msg: &str) {
    emit("[run]     ", msg);
}

fn dry_run_msg(msg: &str) {
    emit("[dry-run] ", msg);
}

fn elivagar_exe(cli: &Cli) -> Result<PathBuf, DevError> {
    cli.elivagar
        .clone()
        .or_else(|| std::env::var_os("BROKKR_WITH_EXE").map(PathBuf::from))
        .ok_or_else(|| {
            DevError::Config(
                "supply --elivagar PATH or BROKKR_WITH_EXE (run it as brokkr run tilegen or ocean-build)"
                    .into(),
            )
        })
}

fn run_tilegen(
    cli: &Cli,
    dataset: &str,
    variant: &str,
    block: &str,
    skip_to: Option<&str>,
) -> Result<(), DevError> {
    let paths = config::load(cli.host.as_deref())?;
    // Block first, as brokkr resolved it before the input.
    let tg = tilegen::resolve_tilegen(&paths, block)?;
    // Refused before the run as well as at admission, so a dry run says so
    // and no build is spent on an archive the store would not take.
    if tg.profile.as_str() != archive_store::STORED_PROFILE {
        return Err(DevError::Config(format!(
            "[<host>.tilegen.{block}] names profile {}, and the archive store holds {} \
             builds only (its slots carry no profile); build other profiles with brokkr \
             bench, which writes outside the store",
            tg.profile,
            archive_store::STORED_PROFILE
        )));
    }
    let pbf = tilegen::resolve_pbf(&paths, dataset, variant)?;
    let args = tilegen::run_args(&paths, &tg, &pbf, skip_to)?;
    // Refused before the run, not after it: a key brokkr could not name would
    // otherwise leave a finished archive stranded in scratch.
    ArchiveKey::new(dataset, variant, "0")?;

    if cli.dry_run {
        dry_run_msg(&format!("elivagar {}", args.join(" ")));
        // The commit is read from the archive after the run, so a dry run
        // can only name the slot it fills.
        dry_run_msg(&format!(
            "output: {}",
            ArchiveStore::new(&paths.output_dir)
                .path_for(&ArchiveKey::new(dataset, variant, "COMMIT")?)
                .display()
        ));
        dry_run_msg(
            "COMMIT is the commit the elivagar binary was built from, read from the \
             archive's provenance; a dirty build is stored as COMMIT+dirty instead",
        );
        // COMMIT never names a stored archive, so this is the eviction a new
        // clean slot causes; replacing an existing revision's archive evicts
        // less, a dirty build evicts only among dirty builds, and a resume
        // refused from a clean slot holding a full run evicts nothing.
        let doomed = ArchiveStore::new(&paths.output_dir)
            .would_evict(&ArchiveKey::new(dataset, variant, "COMMIT")?)?;
        for path in &doomed {
            dry_run_msg(&format!(
                "would evict {} (retention keeps {})",
                path.display(),
                archive_store::TILEGEN_RETENTION
            ));
        }
        if skip_to.is_some() && !doomed.is_empty() {
            dry_run_msg(
                "the eviction above assumes admission; a resume refused from a clean slot \
                 holding a full run evicts nothing",
            );
        }
        dry_run_msg("ok");
        return Ok(());
    }

    let exe = elivagar_exe(cli)?;
    prepare_tilegen(&paths, skip_to.is_some())?;
    run_child(&exe, &args, &paths.root)?;
    admit(&paths, dataset, variant)
}

/// Clear the scratch output. Recreate elivagar's `--tmp-dir` only on full
/// runs, leaving cleanup to elivagar when it is the scratch dir itself.
fn prepare_tilegen(paths: &Paths, resume: bool) -> Result<(), DevError> {
    std::fs::create_dir_all(&paths.scratch_dir)?;
    if !resume {
        let tmp_dir = paths.tilegen_tmp();
        if tmp_dir != paths.scratch_dir {
            match std::fs::remove_dir_all(&tmp_dir) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            std::fs::create_dir_all(&tmp_dir)?;
        }
    }
    match std::fs::remove_file(paths.tilegen_scratch_output()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Run the child with inherited stdio, printing the argv and the wall as
/// brokkr's run mode does. A nonzero exit is passed through; a signal exits
/// 128 plus its number.
fn run_child(exe: &Path, args: &[String], cwd: &Path) -> Result<(), DevError> {
    use std::os::unix::process::ExitStatusExt;

    run_msg(&format!("{} {}", exe.display(), args.join(" ")));
    let start = Instant::now();
    let status = std::process::Command::new(exe)
        .args(args)
        .current_dir(cwd)
        .status()
        .map_err(|e| DevError::Config(format!("failed to run {}: {e}", exe.display())))?;
    if !status.success() {
        let code = status
            .code()
            .or_else(|| status.signal().map(|s| 128 + s))
            .unwrap_or(1);
        return Err(DevError::ExitCode(code));
    }
    run_msg(&format!("elapsed={}ms", start.elapsed().as_millis()));
    Ok(())
}

/// Move the scratch output into the store under the short hash of the commit
/// the elivagar binary was built from, as the archive's own provenance
/// records it - not the live HEAD, which `--with-commit` decouples from the
/// binary. Every way of ending without a durable archive is an error, and the
/// scratch output is left in place on each, so it can be moved by hand.
fn admit(paths: &Paths, dataset: &str, variant: &str) -> Result<(), DevError> {
    let store = ArchiveStore::new(&paths.output_dir);
    let tmp_dir = paths.tilegen_tmp();
    let admitted = store.admit(
        &paths.tilegen_scratch_output(),
        dataset,
        variant,
        &[paths.scratch_dir.as_path(), &tmp_dir],
    )?;
    let built = &admitted.built;
    let key = &admitted.key;
    let token = key.commit();
    let commit = built.commit.short();
    let head = git::head(&paths.root).ok().as_ref().map(git::Commit::short);
    if head.as_deref() != Some(commit.as_str()) {
        run_msg(&format!(
            "the elivagar binary was built from {commit}, not the checkout's HEAD{}; \
             naming the archive by {token}",
            head.map(|h| format!(" {h}")).unwrap_or_default()
        ));
    }
    if built.dirty == Some(true) {
        run_msg(&format!(
            "dirty build based on {commit}: stored as {token}, apart from the clean build \
             of {commit}"
        ));
    }
    run_msg(&format!("output: {}", admitted.path.display()));
    if admitted.replaced {
        run_msg(&format!(
            "replaced the earlier {variant} archive of {}; the store keeps one per revision, \
             so copy an archive elsewhere and address it with --file to keep both",
            key.commit()
        ));
    }
    for path in &admitted.evicted {
        run_msg(&format!(
            "evicted {} (retention keeps {})",
            path.display(),
            archive_store::TILEGEN_RETENTION
        ));
    }
    Ok(())
}

/// `list`: every stored archive of each configured group, newest first.
/// `evict-next` marks the archive the next new-revision tilegen of a full
/// group removes; `dirty` marks a dirty build's slot, `<commit>+dirty`;
/// `not-in-head` marks a commit HEAD's history does not contain, such as one
/// a rebase or an amend rewrote.
fn run_list(cli: &Cli, dataset: Option<&str>, variant: Option<&str>) -> Result<(), DevError> {
    let paths = config::load(cli.host.as_deref())?;
    let store = ArchiveStore::new(&paths.output_dir);
    let mut any = false;
    for (d, v) in clean::configured_groups(&paths) {
        if dataset.is_some_and(|want| want != d) || variant.is_some_and(|want| want != v) {
            continue;
        }
        let group = store.group(&d, &v)?;
        if group.is_empty() {
            continue;
        }
        any = true;
        println!(
            "{d} {v} ({} of {} kept)",
            group.len(),
            archive_store::TILEGEN_RETENTION
        );
        // Retention windows clean and dirty builds apart; each full class
        // loses its own oldest next.
        let oldest_of = |dirty: bool| {
            let class: Vec<_> = group
                .iter()
                .filter(|a| archive_store::is_dirty_token(&a.commit) == dirty)
                .collect();
            (class.len() >= archive_store::TILEGEN_RETENTION)
                .then(|| class.last().map(|a| a.path.clone()))
                .flatten()
        };
        let doomed = [oldest_of(false), oldest_of(true)];
        for archive in &group {
            let mut marks = Vec::new();
            if doomed.iter().flatten().any(|p| *p == archive.path) {
                marks.push("evict-next");
            }
            let base = archive
                .commit
                .strip_suffix(archive_store::DIRTY_SUFFIX)
                .unwrap_or(&archive.commit);
            if base.len() != archive.commit.len() {
                marks.push("dirty");
            }
            if !git::is_ancestor_of_head(&paths.root, base) {
                marks.push("not-in-head");
            }
            let when = humantime(archive.modified);
            #[allow(clippy::cast_precision_loss)]
            let mb = archive.size as f64 / 1e6;
            let subject = git::subject(&paths.root, base).unwrap_or_default();
            let marks = if marks.is_empty() {
                String::new()
            } else {
                format!(" [{}]", marks.join(", "))
            };
            println!(
                "  {}  {when}  {mb:>8.1} MB  {subject}{marks}",
                archive.commit
            );
        }
    }
    if !any {
        println!("no stored archives in {}", paths.output_dir.display());
    }
    Ok(())
}

/// A modification time as local `YYYY-MM-DD HH:MM`, via `date`, so the kit
/// needs no time-zone dependency.
fn humantime(t: std::time::SystemTime) -> String {
    let secs = t
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    std::process::Command::new("date")
        .args(["-d", &format!("@{secs}"), "+%Y-%m-%d %H:%M"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map_or_else(
            || format!("@{secs}"),
            |o| String::from_utf8_lossy(&o.stdout).trim().to_owned(),
        )
}

/// `archive`: the resolved path alone on stdout, untagged, so it can be
/// handed straight to `brokkr run elivagar -- inspect <path>`.
fn run_archive(
    cli: &Cli,
    dataset: &str,
    variant: &str,
    commit: Option<&str>,
    file: Option<&str>,
) -> Result<(), DevError> {
    let paths = config::load(cli.host.as_deref())?;
    let path = ArchiveStore::new(&paths.output_dir).resolve(
        dataset,
        variant,
        commit,
        file,
        &paths.root,
    )?;
    println!("{}", path.display());
    Ok(())
}

fn run_clean(cli: &Cli, archives: bool, keep: usize) -> Result<(), DevError> {
    let paths = config::load(cli.host.as_deref())?;
    let report = clean::clean(
        &paths,
        CleanOpts {
            archives: archives.then_some(keep),
            dry_run: cli.dry_run,
        },
    )?;
    let msg = if cli.dry_run { dry_run_msg } else { run_msg };
    for line in &report.lines {
        msg(line);
    }
    if report.lines.is_empty() {
        msg("nothing to clean");
    }
    Ok(())
}

/// `ocean-build`: one shot per shapefile release. The invocation is derived
/// entirely from `[<host>.tilegen.default].ocean`, the same block tilegen
/// reads, so builder and consumer cannot drift on spelling. Rotating the
/// artifact is an output-changing event: the next corpus check refuses on the
/// artifact key until the corpus is re-blessed.
fn run_ocean_build(cli: &Cli) -> Result<(), DevError> {
    let paths = config::load(cli.host.as_deref())?;
    let tg = tilegen::resolve_tilegen(&paths, DEFAULT_TILEGEN)?;
    let (args, output_path) = tilegen::ocean_build_args(&paths, &tg)?;
    if cli.dry_run {
        dry_run_msg(&format!("elivagar {}", args.join(" ")));
        dry_run_msg(&format!("output: {}", output_path.display()));
        dry_run_msg("ok");
        return Ok(());
    }
    let exe = elivagar_exe(cli)?;
    run_child(&exe, &args, &paths.root)
}
