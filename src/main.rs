mod audit;
mod backend;
mod config;
mod error;
mod flags;
mod frontmatter;
mod manifest;
mod markdown;
mod obsidian;
mod ops;
mod pathutil;
mod report;
mod slides;
mod ui;
mod workspace;

mod commands;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

use commands::{
    audit_cmd, check_cmd, commit_cmd, config_cmd, diff, extract, flags_cmd, init, process,
    reconcile, recover, report_schema_cmd, sources_cmd, status,
};
use config::AiBackend;

fn main() {
    crate::ui::init_color();
    let cli = Cli::parse();
    let result = dispatch(cli);
    if let Err(e) = result {
        eprintln!("error: {:#}", e);
        std::process::exit(1);
    }
}

fn dispatch(cli: Cli) -> anyhow::Result<()> {
    match cli.command {
        Command::Init {
            vault_root,
            instructions_only,
        } => init::run(vault_root, instructions_only),

        Command::Process {
            session,
            for_course,
            course,
            source,
            topic,
            resource,
            include_resource,
            max_images,
            dry_run,
            backend,
            fixture,
            agy_model,
            claude_model,
            resume,
            next,
            all,
        } => {
            if resume {
                return recover::run(recover::RecoverArgs {
                    resume: true,
                    discard: false,
                    reset: false,
                });
            }
            process::run(process::ProcessArgs {
                session,
                for_course,
                course,
                sources: source,
                topic,
                resource,
                include_resources: include_resource,
                max_images,
                dry_run,
                backend,
                fixture,
                agy_model,
                claude_model,
                next,
                all,
            })
        }

        Command::Status { json, topic } => status::run(status::StatusArgs { json, topic }),

        Command::Diff { session } => diff::run(diff::DiffArgs { session }),

        Command::Flags { subcommand } => match subcommand {
            FlagsSubcommand::List { all } => {
                flags_cmd::run(flags_cmd::FlagsSubcommand::List { all })
            }
            FlagsSubcommand::Resolve { id, follow_up } => {
                flags_cmd::run(flags_cmd::FlagsSubcommand::Resolve { id, follow_up })
            }
            FlagsSubcommand::Show { id } => flags_cmd::run(flags_cmd::FlagsSubcommand::Show { id }),
        },

        Command::Sources {
            subcommand,
            course,
            unused,
            dormant,
            untagged,
            json,
        } => match subcommand {
            None => sources_cmd::run(sources_cmd::SourcesSubcommand::List(
                sources_cmd::ListArgs {
                    course,
                    unused,
                    dormant,
                    untagged,
                    json,
                },
            )),
            Some(SourcesSubcommand::Tag {
                patterns,
                courses,
                replace,
                remove,
                dry_run,
            }) => sources_cmd::run(sources_cmd::SourcesSubcommand::Tag(sources_cmd::TagArgs {
                patterns,
                courses,
                mode: if replace {
                    sources_cmd::TagMode::Replace
                } else if remove {
                    sources_cmd::TagMode::Remove
                } else {
                    sources_cmd::TagMode::Add
                },
                dry_run,
            })),
        },

        Command::Extract {
            session,
            kind,
            stdout,
        } => extract::run(extract::ExtractArgs {
            session,
            kind,
            stdout,
        }),

        Command::Reconcile {
            notify,
            rename_spaces,
            reset,
        } => reconcile::run(reconcile::ReconcileArgs {
            notify,
            rename_spaces,
            quiet: false,
            reset,
        }),

        Command::Recover {
            resume,
            discard,
            reset,
        } => recover::run(recover::RecoverArgs {
            resume,
            discard,
            reset,
        }),

        Command::Audit {
            reindex,
            fix,
            apply,
            show_discrepancies,
        } => audit_cmd::run(audit_cmd::AuditArgs {
            reindex,
            fix,
            apply,
            show_discrepancies,
        }),

        Command::Check { workspace } => check_cmd::run(check_cmd::CheckArgs { workspace }),

        Command::Commit { workspace, dry_run } => {
            commit_cmd::run(commit_cmd::CommitArgs { workspace, dry_run })
        }

        Command::ReportSchema => report_schema_cmd::run(),

        Command::Config {
            set,
            show,
            add_course,
            archive,
            migrate,
            apply,
        } => config_cmd::run(config_cmd::ConfigArgs {
            set,
            show,
            add_course,
            archive,
            migrate,
            apply,
        }),
    }
}

// ── CLI definition ────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(
    name = "csnotes",
    about = "AI-assisted synthesis of graduate lecture notes",
    // Cargo version plus git commit and date; see build.rs.
    version = env!("CSNOTES_VERSION")
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Scaffold a new vault with directory structure and instruction files.
    Init {
        /// Path for the vault root (defaults to current directory).
        #[arg(long)]
        vault_root: Option<PathBuf>,
        /// Only write instruction files into an existing vault; skip
        /// directory scaffolding and config prompts.
        #[arg(long)]
        instructions_only: bool,
    },

    /// Run an AI synthesis session against pending notes.
    ///
    /// Three scope modes:
    ///   Session (default): process one lecture's raw notes → _synthetic/ updates.
    ///   Topic (--topic):   review an existing topic without new input.
    ///   Course (--course): assemble all processed sessions for a course → journal entry.
    Process {
        /// Process a specific session by date (e.g. 2026-07-28 or 07-28).
        #[arg(long)]
        session: Option<String>,

        /// Disambiguate --session when the same date exists in multiple courses.
        /// Example: --session 07-28 --for-course CS101
        #[arg(long)]
        for_course: Option<String>,

        /// Assemble a course-wide workspace (all processed sessions + course-tagged sources).
        /// Example: --course CPSC5002
        #[arg(long)]
        course: Option<String>,

        /// Process source files by ID or path prefix.
        /// Exact ID: `Textbooks/SICP/Chapter-01`.
        /// Prefix: `Textbooks/SICP` expands to all chapters under that path.
        /// Multiple values accepted: `--source A --source B` or `--source A B`.
        #[arg(long, num_args = 1..)]
        source: Vec<String>,

        /// Study/review session focused on an existing topic (no new input).
        #[arg(long)]
        topic: Option<String>,

        /// Process a self-directed study resource by ID or fuzzy name.
        /// Example: --resource Coursera/ML-Refresher  or  --resource ml-refresher
        #[arg(long)]
        resource: Option<String>,

        /// Include a resource's notes alongside a course workspace (fuzzy match supported).
        /// Example: --course CPSC5002 --include-resource ml-refresher
        #[arg(long, num_args = 1..)]
        include_resource: Vec<String>,

        /// Most images (visual slides, scanned pages, image artifacts) to copy
        /// into the workspace; the rest stay as text markers.  Raise it for a
        /// long scanned exam or an image-heavy deck.
        #[arg(long, value_name = "N", default_value_t = crate::slides::MAX_IMAGES_PER_WORKSPACE)]
        max_images: usize,

        /// Print what would happen without launching or mutating anything.
        #[arg(long)]
        dry_run: bool,

        /// AI backend to use (overrides config default_backend).
        #[arg(short = 'm', long = "backend", value_enum)]
        backend: Option<AiBackend>,

        /// Fixture set name for --backend mock.
        #[arg(long, hide = true)]
        fixture: Option<String>,

        /// Gemini model to use for this session (overrides agy_model in config).
        /// Example: gemini-2.5-flash, gemini-2.5-pro
        #[arg(long)]
        agy_model: Option<String>,

        /// Claude model to use for this session (overrides the claude CLI default).
        /// Example: claude-opus-4-8, claude-sonnet-4-6
        #[arg(long)]
        claude_model: Option<String>,

        /// Resume an in-progress session (equivalent to `csnotes recover --resume`).
        #[arg(long)]
        resume: bool,

        /// Auto-select the oldest pending session when multiple are unprocessed.
        /// Useful for working through a backlog without specifying --session each time.
        #[arg(long)]
        next: bool,

        /// Process all unprocessed sessions in chronological order.
        /// Combine with --for-course to restrict to one course.
        /// Incompatible with --session, --next, --course, --topic, --resource, --source.
        #[arg(long, conflicts_with_all = ["session", "next", "course", "topic", "resource"])]
        all: bool,
    },

    /// Show processing status for sessions, sources, topics, and flags.
    Status {
        /// Emit compact JSON instead of human-readable output.
        #[arg(long)]
        json: bool,
        /// Show detailed view for a single topic by name.
        #[arg(long)]
        topic: Option<String>,
    },

    /// Show a semantic diff of the last session's changes.
    Diff {
        #[arg(long)]
        session: Option<String>,
    },

    /// Manage review flags.
    Flags {
        #[command(subcommand)]
        subcommand: FlagsSubcommand,
    },

    /// List registered sources by course, with how many notes credit each.
    ///
    /// Without a subcommand: the inventory.  Groups sources by course tag
    /// (active courses first, then untagged, then dormant — tagged only with
    /// retired courses, collapsed unless --dormant).  "Used" = credited in a
    /// note's frontmatter or ingested by `process --source`.
    #[command(args_conflicts_with_subcommands = true)]
    Sources {
        #[command(subcommand)]
        subcommand: Option<SourcesSubcommand>,
        /// Only sources visible to this course (tagged with it, or untagged).
        #[arg(long)]
        course: Option<String>,
        /// Only sources nothing has drawn on yet.
        #[arg(long)]
        unused: bool,
        /// Only dormant sources, listed in full.
        #[arg(long)]
        dormant: bool,
        /// Only untagged sources.
        #[arg(long)]
        untagged: bool,
        /// Emit JSON instead of human-readable output.
        #[arg(long)]
        json: bool,
    },

    /// Extract action items, deadlines, and questions from raw notes.
    Extract {
        #[arg(long)]
        session: Option<String>,
        /// Filter by type: actions | deadlines | questions
        #[arg(long = "type")]
        kind: Option<String>,
        #[arg(long)]
        stdout: bool,
    },

    /// Scan for new files and register them in the manifest.
    Reconcile {
        /// Emit a desktop notification if new files are found.
        #[arg(long)]
        notify: bool,
        /// Rename space-containing filenames (hyphens | underscores).
        /// Without this flag, spaces are flagged but not renamed.
        #[arg(long, value_name = "STYLE")]
        rename_spaces: Option<String>,
        /// Wipe all registered sessions and sources, then re-scan from scratch.
        /// Use this when files have been moved or renamed outside of csnotes.
        /// Bails if a session is currently in progress.
        #[arg(long)]
        reset: bool,
    },

    /// Resume or discard an in-progress session after a crash.
    Recover {
        /// Resume the interrupted session.
        #[arg(long)]
        resume: bool,
        /// Discard the workspace without resuming.
        #[arg(long)]
        discard: bool,
        /// Rebuild _synthetic/ from vault state and clear the session report.
        /// The workspace structure (raw notes, _session.md, sources) is preserved.
        #[arg(long)]
        reset: bool,
    },

    /// Run vault invariant checks; optionally rebuild the manifest.
    Audit {
        /// Rebuild csnotes.json from frontmatter + filesystem.
        #[arg(long)]
        reindex: bool,
        /// Show mechanical repairs without writing anything (dry-run):
        /// missing block anchors, anchors stranded at the end of a note
        /// (moved to after the intro paragraph so index embeds show the
        /// summary), and uncredited source wikilinks.
        /// Combine with --apply to execute.
        #[arg(long)]
        fix: bool,
        /// Execute the repairs shown by --fix.
        #[arg(long)]
        apply: bool,
        /// Diff manifest topics against the actual filesystem and report
        /// stale entries (manifest-only) and untracked files (disk-only).
        #[arg(long)]
        show_discrepancies: bool,
    },

    /// Print the authoritative `_session_report.json` schema as Markdown.
    ///
    /// The output is generated from the live Rust types — enum values are
    /// serialized directly so they can never go stale.  Run this from inside
    /// a workspace to get a schema reference without leaving the session.
    ReportSchema,

    /// Check workspace invariants from inside an active AI session.
    ///
    /// Run this from the workspace directory before exiting to surface broken
    /// wikilinks, missing block anchors, and duplicate block IDs — the same
    /// checks the teardown pipeline runs, but early enough to fix them.
    /// Exits with code 1 if hard violations are found.
    Check {
        /// Workspace root to check (defaults to current directory).
        #[arg(long)]
        workspace: Option<std::path::PathBuf>,
    },

    /// Commit the current batch of ops to the vault from inside an active session.
    ///
    /// Runs the teardown pipeline (preconditions → structural ops → content ops
    /// → invariant suite → merge-back) without ending the session.  The
    /// workspace persists so work can continue and more ops can be committed.
    ///
    /// Run from the workspace directory.  Use --dry-run to preview what would
    /// run without executing.
    Commit {
        /// Workspace root to commit from (defaults to current directory).
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Preview what would run without executing anything.
        #[arg(long)]
        dry_run: bool,
    },

    /// Read or update vault configuration.
    Config {
        /// Set a config value (key=value). Run `config --help` to see all keys.
        #[arg(
            long,
            long_help = "\
Set a config value (key=value).

Workflow settings:

  filename_format=<template>
      Note filename template. Required token: {course}.
      Optional: {yyyy}, {mm}, {dd}.  Example: {course}-{mm}-{dd}

  default_backend=claude|agy|mock
      AI backend used when --backend is not specified.

  require_recordings=true|false
      Warn when a session has no recording export attached.

  archive_threshold_weeks=<n>
      Weeks of inactivity before a course is considered archived in status output.

  agy_model=<name>
      Gemini model for the agy backend (e.g. gemini-2.5-pro).
      Set to empty string to restore the backend default.

  scan_ai_conversations=true|false
      Include AI conversation files in vault audit.

Directory settings (no spaces allowed in values):

  raw_dir=<dir>           vault subdir for raw notes
  recordings_dir=<dir>    vault subdir for recording exports
  artifacts_dir=<dir>     vault subdir for artifacts
  sources_dir=<dir>       vault subdir for source files
  resources_dir=<dir>     vault subdir for self-directed study resources"
        )]
        set: Option<String>,
        /// Print current configuration.
        #[arg(long)]
        show: bool,
        /// Add a course to active_courses.
        #[arg(long)]
        add_course: Option<String>,
        /// Archive a course (removes from active_courses).
        #[arg(long)]
        archive: Option<String>,
        /// Show the rename plan for migrating files to the current
        /// filename_format (dry-run).  Combine with --apply to execute.
        #[arg(long)]
        migrate: bool,
        /// Execute the rename plan shown by --migrate.
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand)]
enum SourcesSubcommand {
    /// Tag sources with the course(s) they belong to.
    ///
    /// Tagged sources only appear in workspaces for those courses.  Writes
    /// `courses:` into each Markdown source's frontmatter (so it survives
    /// `reconcile --reset`) and updates csnotes.json immediately.
    ///
    /// PATTERN is a source ID, a folder prefix (`Textbooks/Starting-Out-with-Java`),
    /// or a glob where `*` stays within one path segment
    /// (`'AI-Conversations/*/Java-*'` — quote it so the shell doesn't expand it).
    ///
    /// Examples:
    ///   csnotes sources tag Textbooks/Starting-Out-with-Java --course CPSC5001 --course CPSC5002
    ///   csnotes sources tag 'AI-Conversations/*/Cpp-*' --course CPSC5005 --dry-run
    ///   csnotes sources tag Other/BigO-from-online --replace          # untag
    #[command(verbatim_doc_comment)]
    Tag {
        /// Source IDs, folder prefixes, or globs.
        #[arg(required = true)]
        patterns: Vec<String>,
        /// Course to tag with (repeatable).
        #[arg(long = "course", short = 'c')]
        courses: Vec<String>,
        /// Replace existing tags instead of adding (no --course = untag).
        #[arg(long, conflicts_with = "remove")]
        replace: bool,
        /// Remove the given course(s) instead of adding.
        #[arg(long)]
        remove: bool,
        /// Show what would change without writing anything.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum FlagsSubcommand {
    /// List open actionable flags (add --all for threads and changelog).
    List {
        #[arg(long)]
        all: bool,
    },
    /// Mark a flag as resolved.
    Resolve {
        id: String,
        /// Optional follow-up note to record at resolution.
        #[arg(long)]
        follow_up: Option<String>,
    },
    /// Show full details for a flag.
    Show { id: String },
}
