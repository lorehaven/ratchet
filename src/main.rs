use quench_args::{Args, Parser, Subcommand};
use ratchet::docker::registry::Auth;
use ratchet::export::{self, Format, Totals};
use ratchet::plan::{self, Options, Plan};
use ratchet::repo::Settings;
use ratchet::report::{self, Style};
use ratchet::version::Level;
use ratchet::{apply, projects, scan};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(
    name = "ratchet",
    version,
    about = "Finds and applies dependency updates in Maven and Gradle projects, Docker images included"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// List what can be updated; changes nothing
    Check {
        #[command(flatten)]
        common: Common,
        #[command(flatten)]
        display: Display,
        /// Exit with status 2 when there is something to update
        #[arg(long)]
        exit_code: bool,
    },
    /// Write the new versions into the build files
    #[command(visible_alias = "update")]
    Upgrade {
        #[command(flatten)]
        common: Common,
        #[command(flatten)]
        display: Display,
        /// Show the changes without writing them
        #[arg(long)]
        dry_run: bool,
        /// Ask about each change
        #[arg(long, short)]
        interactive: bool,
    },
    /// Check every project below a directory and write the findings to files; changes no build file
    Report {
        #[command(flatten)]
        common: Common,
        /// File to write; .txt, .json, .csv or .html chooses the format; repeatable
        #[arg(long, short, value_name = "FILE", required = true)]
        output: Vec<PathBuf>,
    },
}

/// How a plan is printed.
#[derive(Args, Debug)]
struct Display {
    /// Print JSON
    #[arg(long)]
    json: bool,
    /// Show skipped declarations and every library sharing a version
    #[arg(long, short)]
    verbose: bool,
}

#[derive(Args, Debug)]
struct Common {
    /// Project directory, directory of projects, or one build file
    #[arg(value_name = "PATH", default_value = ".")]
    path: PathBuf,
    /// Allow major version steps (by default only minor and patch)
    #[arg(long, short = 'm')]
    major: bool,
    /// Allow patch steps only
    #[arg(long, conflicts_with = "major")]
    patch: bool,
    /// Consider pre-releases (alpha, beta, milestone, rc)
    #[arg(long)]
    pre: bool,
    /// Only this library, group, plugin, image or property; `*` is a wildcard; repeatable
    #[arg(long = "package", short = 'p', value_name = "PATTERN")]
    package: Vec<String>,
    /// Leave this one alone; repeatable
    #[arg(long, short = 'x', value_name = "PATTERN")]
    exclude: Vec<String>,
    /// Leave Docker images out
    #[arg(long)]
    no_docker: bool,
    /// Docker configuration to take registry logins from [default: $DOCKER_CONFIG/config.json or
    /// ~/.docker/config.json]
    #[arg(long, value_name = "FILE")]
    docker_config: Option<PathBuf>,
    /// Group or image path (and what is below it) never to be looked up in public repositories; repeatable, or set
    /// RATCHET_PRIVATE to a comma-separated list
    #[arg(long, value_name = "GROUP")]
    private: Vec<String>,
    /// Another repository, as URL or SERVER_ID=URL to use that server's credentials; repeatable
    #[arg(long, value_name = "REPO")]
    repo: Vec<String>,
    /// Maven settings to take repositories, mirrors and credentials from [default: ~/.m2/settings.xml]
    #[arg(long, value_name = "FILE")]
    settings: Option<PathBuf>,
    /// Do not read any Maven settings
    #[arg(long)]
    no_settings: bool,
    /// Ask only repositories named by the project, the settings and --repo
    #[arg(long)]
    no_public: bool,
    /// Ignore Renovate configuration files
    #[arg(long)]
    no_renovate: bool,
    /// Directory holding the presets that `local>` entries refer to
    #[arg(long, value_name = "DIR")]
    preset_dir: Option<PathBuf>,
    /// Simultaneous downloads
    #[arg(long, short = 'j', value_name = "N", default_value_t = 16)]
    jobs: usize,
    /// Seconds to wait for a repository
    #[arg(long, value_name = "SECONDS", default_value_t = 20)]
    timeout: u64,
}

fn settings(common: &Common) -> Result<Settings, String> {
    let default = std::env::var_os("HOME").map(|h| Path::new(&h).join(".m2/settings.xml"));
    let file = common
        .settings
        .clone()
        .or_else(|| default.filter(|p| p.is_file()))
        .filter(|_| !common.no_settings);
    let mut settings = file.map_or_else(|| Ok(Settings::default()), |f| Settings::load(&f))?;
    for repository in &common.repo {
        settings.add_repository(repository);
    }
    if !common.no_docker {
        let default = std::env::var_os("DOCKER_CONFIG")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".docker")))
            .map(|d| d.join("config.json"));
        let file = common
            .docker_config
            .clone()
            .or_else(|| default.filter(|p| p.is_file()));
        if let Some(file) = file {
            settings.docker = Auth::load(&file)?;
        }
    }
    Ok(settings)
}

fn make_plan(common: &Common) -> Result<(Plan, PathBuf), String> {
    let path = common
        .path
        .canonicalize()
        .map_err(|e| format!("{}: {e}", common.path.display()))?;
    let base = if path.is_file() {
        path.parent().unwrap_or(&path).to_path_buf()
    } else {
        path.clone()
    };
    let found = scan::scan_with(&path, !common.no_docker)?;
    if found.files == 0 {
        return Err(format!(
            "no Maven, Gradle or Docker declarations under {}",
            path.display()
        ));
    }
    let options = options(common);
    let terminal = std::io::stderr().is_terminal();
    let progress = move |done: usize, all: usize| {
        if terminal {
            eprint!("\rlooking up versions {done}/{all}");
            if done == all {
                eprint!("\r\x1b[K");
            }
        }
    };
    let plan = plan::plan(&found, &base, &settings(common)?, &options, &progress)?;
    Ok((plan, base))
}

fn options(common: &Common) -> Options {
    Options {
        limit: if common.major {
            Level::Major
        } else if common.patch {
            Level::Patch
        } else {
            Level::Minor
        },
        pre: common.pre,
        select: common.package.clone(),
        exclude: common.exclude.clone(),
        private: std::env::var("RATCHET_PRIVATE")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .chain(common.private.iter().cloned())
            .collect(),
        renovate: !common.no_renovate,
        preset_dir: common.preset_dir.clone(),
        public: !common.no_public,
        jobs: common.jobs,
        timeout: Duration::from_secs(common.timeout),
        docker: !common.no_docker,
    }
}

/// Checks the projects one by one and writes every file asked for.
fn write_report(common: &Common, outputs: &[PathBuf]) -> Result<(), String> {
    // A name that cannot be written to is better known before the lookups than after.
    let outputs = outputs
        .iter()
        .map(|file| {
            if file.is_dir() {
                return Err(format!("{}: is a directory", file.display()));
            }
            Ok((file, Format::from_path(file)?))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let terminal = std::io::stderr().is_terminal();
    let progress = move |name: &str, (n, of): (usize, usize), (done, all): (usize, usize)| {
        if terminal {
            eprint!("\r\x1b[K[{n}/{of}] {name}");
            if all > 0 {
                eprint!(": looking up versions {done}/{all}");
            }
        }
    };
    let findings = projects::check(
        &common.path,
        &settings(common)?,
        &options(common),
        &progress,
    )?;
    if terminal {
        eprint!("\r\x1b[K");
    }
    if findings.projects.is_empty() {
        for warning in &findings.warnings {
            eprintln!("warning: {warning}");
        }
        return Err(format!(
            "no Maven, Gradle or Docker declarations under {}",
            findings.root.display()
        ));
    }
    for (file, format) in outputs {
        if let Some(parent) = file.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        std::fs::write(file, export::render(&findings, format))
            .map_err(|e| format!("{}: {e}", file.display()))?;
        eprintln!("wrote {}", file.display());
    }
    let total = Totals::all(&findings);
    eprintln!(
        "{} project(s): {} to update, {} only beyond the size limit, {} warning(s)",
        findings.projects.len(),
        total.ready,
        total.beyond,
        total.warnings
    );
    Ok(())
}

fn print(display: &Display, plan: &Plan, base: &Path) {
    let output = if display.json {
        let mut json = report::as_json(plan, base);
        json.push('\n');
        json
    } else {
        let colour = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
        report::text(plan, base, Style { colour }, display.verbose)
    };
    // A closed pipe (`ratchet check | head`) is not an error.
    std::io::stdout().write_all(output.as_bytes()).ok();
}

/// Asks about each change; `a` takes the rest, `q` stops asking and keeps what was chosen.
fn choose(plan: &Plan, edits: Vec<usize>) -> Result<Vec<usize>, String> {
    let mut chosen = Vec::new();
    let mut all = false;
    let mut lines = std::io::stdin().lock().lines();
    for index in edits {
        let update = &plan.updates[index];
        if !all {
            eprint!(
                "{}  {} -> {}  [y/N/a/q] ",
                report::subject(update),
                update.site.text,
                update.target.as_deref().unwrap_or_default()
            );
            let answer = lines.next().transpose().map_err(|e| e.to_string())?;
            match answer.as_deref().map(str::trim) {
                Some("y" | "Y") => {}
                Some("a" | "A") => all = true,
                Some("q" | "Q") | None => break,
                _ => continue,
            }
        }
        chosen.push(index);
    }
    Ok(chosen)
}

fn run(cli: Cli) -> Result<ExitCode, String> {
    match cli.command {
        Command::Check {
            common,
            display,
            exit_code,
        } => {
            let (plan, base) = make_plan(&common)?;
            print(&display, &plan, &base);
            let pending = plan.updates.iter().any(|u| u.target.is_some());
            Ok(if exit_code && pending {
                ExitCode::from(2)
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Upgrade {
            common,
            display,
            dry_run,
            interactive,
        } => {
            if interactive && display.json {
                return Err("--interactive and --json do not go together".to_string());
            }
            let (plan, base) = make_plan(&common)?;
            print(&display, &plan, &base);
            let mut chosen: Vec<usize> = (0..plan.updates.len())
                .filter(|&i| plan.updates[i].target.is_some())
                .collect();
            if interactive {
                chosen = choose(&plan, chosen)?;
            }
            let edits: Vec<_> = chosen
                .into_iter()
                .filter_map(|i| {
                    let update = &plan.updates[i];
                    Some((update.site.clone(), update.target.clone()?))
                })
                .collect();
            if dry_run {
                eprintln!("dry run: nothing written");
            } else if !edits.is_empty() {
                let files = apply::apply(&edits)?;
                eprintln!(
                    "updated {} version(s) in {} file(s)",
                    edits.len(),
                    files.len()
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Report { common, output } => {
            write_report(&common, &output)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn main() -> ExitCode {
    run(Cli::parse()).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        ExitCode::FAILURE
    })
}
