/// Workspace assembly and teardown.
///
/// The AI session runs entirely inside an out-of-vault workspace:
///
///   <data-local-dir>/csnotes/workspaces/<run_id>/   (see `workspace_base_dir`)
///     CLAUDE.md  (or GEMINI.md)            ← copied from _csnotes/instructions/
///     synthesis.md                          ← copied from _csnotes/instructions/
///     _session.md                           ← rendered briefing
///     _sources_index.md                     ← source metadata; consult before reading source files
///     _session_report.json                  ← written by AI on exit
///     _workspace_meta.json                  ← vault root + run_id + committed ops history
///     input_raw_*.md                        ← raw notes (XML-wrapped, read-only)
///     input_*.md                            ← recordings / artifacts (XML-wrapped, read-only)
///     sources/                              ← source files (XML-wrapped, read-only)
///     _images/                              ← visual-slide renders + image artifacts (read-only)
///     _synthetic/                           ← writable working copy
///     _vault_stems.json                     ← lowercased stems of all other vault files
///
/// The vault is never touched until the brief, snapshot-guarded merge-back.
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::{SkillVariant, VaultConfig};
use crate::error::CsnotesError;
use crate::flags::FlagStore;
use crate::manifest::{Manifest, SessionEntry, SourceEntry};
use crate::obsidian::collect_all_block_ids;
use crate::report::Op;

// ── Workspace metadata ────────────────────────────────────────────────────────

pub const WORKSPACE_META_FILENAME: &str = "_workspace_meta.json";

/// Marker file written when the invariant suite fails during teardown.
/// Presence tells `recover --resume` to re-launch the AI rather than
/// re-running teardown (which would loop forever on the same violation).
pub const INVARIANT_FAILED_MARKER: &str = ".csnotes_invariant_failed";

/// Sidecar written into every workspace at assemble time.
/// Consumed by `csnotes commit` to locate the vault root without relying on
/// the calling shell's working directory, and to track progressive commit state.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct WorkspaceMeta {
    pub vault_root: PathBuf,
    pub run_id: String,
    /// Ops already committed to the vault via `csnotes commit`.
    /// The CLI owns this list — it is the ground truth of what has been
    /// executed, regardless of how the AI may have rewritten the report.
    /// Teardown skips re-executing these; `csnotes commit` uses `.len()` as
    /// the cursor into `report.operations`.
    #[serde(default)]
    pub committed_ops: Vec<crate::report::Op>,
    /// Session IDs that must appear in `report.scope.sessions`.
    /// Populated only for `WorkspaceScope::MultiSession` workspaces; empty
    /// for single-session and all other scope types.
    /// Teardown uses this to detect a partial report and re-enter the AI.
    #[serde(default)]
    pub expected_sessions: Vec<String>,
}

impl WorkspaceMeta {
    pub fn load(workspace_root: &Path) -> Result<Self> {
        let path = workspace_root.join(WORKSPACE_META_FILENAME);
        let content =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        Ok(serde_json::from_str(&content)?)
    }

    pub fn save(&self, workspace_root: &Path) -> Result<()> {
        let path = workspace_root.join(WORKSPACE_META_FILENAME);
        let content = serde_json::to_string_pretty(self)?;
        fs::write(&path, content)?;
        Ok(())
    }
}

// ── Workspace paths ───────────────────────────────────────────────────────────

/// Determine the base directory for workspaces.
///
/// Priority: `$CSNOTES_WORKSPACE_DIR` → `<data-local-dir>/csnotes/workspaces`
/// (`~/Library/Application Support` on macOS, `$XDG_DATA_HOME` or
/// `~/.local/share` on Linux).
///
/// Workspaces deliberately do NOT live under `$TMPDIR` / `$XDG_RUNTIME_DIR`:
/// a session can stay open for days, and the OS sweeps temp directories
/// (macOS deletes files in `$TMPDIR` untouched for ~3 days; runtime dirs
/// vanish at logout).  A workspace that loses files mid-session used to look
/// like the AI deleting notes, and merge-back propagated that to the vault.
pub fn workspace_base_dir() -> Result<PathBuf> {
    let base = match std::env::var_os("CSNOTES_WORKSPACE_DIR") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => dirs::data_local_dir()
            .context("cannot determine a local data directory for csnotes workspaces (set CSNOTES_WORKSPACE_DIR)")?
            .join("csnotes")
            .join("workspaces"),
    };
    fs::create_dir_all(&base)
        .with_context(|| format!("creating workspace directory {}", base.display()))?;
    Ok(base)
}

/// Generate a new run ID (UUIDv4, truncated to 8 hex chars for readability).
pub fn new_run_id() -> String {
    Uuid::new_v4().to_string()[..8].to_string()
}

// ── Assembly ──────────────────────────────────────────────────────────────────

/// Parameters for assembling a workspace.
pub struct WorkspaceParams<'a> {
    pub vault_root: &'a Path,
    pub config: &'a VaultConfig,
    pub manifest: &'a Manifest,
    pub run_id: &'a str,
    pub scope: WorkspaceScope,
    /// Task-level skill variant (drives which source instruction file is copied).
    pub skill_variant: SkillVariant,
    /// Backend being launched (drives the workspace discovery filename: CLAUDE.md / GEMINI.md).
    pub backend_kind: crate::config::AiBackend,
    /// If true, print what would happen but don't create anything.
    pub dry_run: bool,
    /// Additional resource IDs to include alongside the primary scope (used with Course scope).
    pub include_resources: Vec<String>,
    /// Most images (rendered slides, scanned pages, image artifacts) copied
    /// into the workspace.  Default `crate::slides::MAX_IMAGES_PER_WORKSPACE`.
    pub max_images: usize,
}

pub enum WorkspaceScope {
    Session {
        session_id: String,
    },
    /// Two or more unprocessed sessions assembled into one workspace.
    /// All inputs are present; the AI processes them together in one pass.
    /// The report must list every session ID in `scope.sessions`.
    MultiSession {
        session_ids: Vec<String>,
    },
    /// One or more source files to ingest (dedicated source-processing session).
    /// Accepts exact source IDs or path prefixes expanded at call time.
    Source {
        source_ids: Vec<String>,
    },
    Topic {
        topic: String,
    },
    /// All processed sessions for a given course plus course-tagged sources.
    Course {
        course: String,
    },
    /// Notes from a self-directed study resource (online course, tutorial, book, etc.).
    Resource {
        resource_id: String,
    },
}

/// Assemble the workspace and return its root path.
pub fn assemble(params: &WorkspaceParams<'_>) -> Result<PathBuf> {
    let base = workspace_base_dir()?;
    let workspace_root = base.join(params.run_id);

    if workspace_root.exists() {
        bail!(CsnotesError::WorkspaceExists(workspace_root));
    }

    if params.dry_run {
        crate::ui::suspend(|| {
            println!(
                "dry-run: workspace would be created at {}",
                workspace_root.display()
            )
        });
        return Ok(workspace_root);
    }

    fs::create_dir_all(&workspace_root).context("creating workspace directory")?;

    // 1. Copy instruction files
    copy_instruction_files(
        params.vault_root,
        params.config,
        params.skill_variant,
        params.backend_kind,
        &workspace_root,
    )?;

    // 2. Copy and wrap session inputs (raw notes, recordings, artifacts)
    if let WorkspaceScope::Session { session_id } = &params.scope {
        let entry = params
            .manifest
            .sessions
            .get(session_id)
            .ok_or_else(|| CsnotesError::SessionNotFound(session_id.clone()))?;
        wrap_session_inputs(params.vault_root, entry, &workspace_root, params.max_images)?;
    }
    if let WorkspaceScope::MultiSession { session_ids } = &params.scope {
        for session_id in session_ids {
            let entry = params
                .manifest
                .sessions
                .get(session_id)
                .ok_or_else(|| CsnotesError::SessionNotFound(session_id.clone()))?;
            wrap_session_inputs(params.vault_root, entry, &workspace_root, params.max_images)?;
        }
    }
    if let WorkspaceScope::Course { course } = &params.scope {
        for entry in course_sessions_newest_first(params.manifest, course) {
            let raw_path = params.vault_root.join(&entry.raw_note);
            let raw_empty = !raw_path.exists()
                || fs::read_to_string(&raw_path)
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true);
            if entry.recording_missing && raw_empty {
                continue;
            }
            wrap_session_inputs(params.vault_root, entry, &workspace_root, params.max_images)?;
        }
    }

    // 2b. Copy resource notes (primary Resource scope or --include-resource additions).
    if let WorkspaceScope::Resource { resource_id } = &params.scope {
        copy_resource_notes_to_workspace(
            params.vault_root,
            &params.config.resources_dir,
            resource_id,
            &workspace_root,
        )?;
    }
    for resource_id in &params.include_resources {
        copy_resource_notes_to_workspace(
            params.vault_root,
            &params.config.resources_dir,
            resource_id,
            &workspace_root,
        )?;
    }

    // 3. Copy sources into sources/ and write _sources_index.md
    let large_sources = copy_sources_to_workspace(
        params.vault_root,
        params.manifest,
        &params.scope,
        &params.config.active_courses,
        &workspace_root,
        params.max_images,
    )?;
    write_sources_index(
        params.manifest,
        &params.scope,
        &params.config.active_courses,
        &workspace_root,
        &large_sources,
    )?;

    // 4. Writable copy of _synthetic/
    let vault_synthetic = params.vault_root.join(&params.config.synthetic_dir);
    let ws_synthetic = workspace_root.join(&params.config.synthetic_dir);
    if vault_synthetic.exists() {
        copy_dir(&vault_synthetic, &ws_synthetic)?;
    } else {
        fs::create_dir_all(&ws_synthetic)?;
    }

    // 5. Index vault files outside _synthetic/ and write _vault_stems.json so
    //    the invariant checker can validate cross-vault wikilinks.
    let vault_files = write_vault_stems(params.vault_root, params.config, &workspace_root)?;

    // 6. Render _session.md (includes the vault file index section)
    render_session_md(params, &workspace_root, &vault_files)?;

    // 7. Write _workspace_meta.json so `csnotes commit` can locate the vault
    //    and track progressive commit state without shell-cwd assumptions.
    let expected_sessions = match &params.scope {
        WorkspaceScope::MultiSession { session_ids } => session_ids.clone(),
        _ => Vec::new(),
    };
    WorkspaceMeta {
        vault_root: params.vault_root.to_path_buf(),
        run_id: params.run_id.to_string(),
        committed_ops: Vec::new(),
        expected_sessions,
    }
    .save(&workspace_root)?;

    // 8. Write .claude/settings.json with PreToolUse hooks that block
    //    destructive file operations the CLI must own (mv, rm .md, etc.).
    write_workspace_hooks(&workspace_root)?;

    Ok(workspace_root)
}

// ── Instruction files ─────────────────────────────────────────────────────────

fn copy_instruction_files(
    vault_root: &Path,
    config: &VaultConfig,
    skill_variant: SkillVariant,
    backend_kind: crate::config::AiBackend,
    workspace_root: &Path,
) -> Result<()> {
    let src_filename = match skill_variant {
        SkillVariant::Claude => "claude.md",
        SkillVariant::Gemini => "gemini.md",
        SkillVariant::CourseReview => "course-review.md",
        SkillVariant::ResourceReview => "resource-review.md",
    };
    let dest_name = match backend_kind {
        crate::config::AiBackend::Claude | crate::config::AiBackend::Mock => "CLAUDE.md",
        crate::config::AiBackend::Agy => "GEMINI.md",
    };
    let instruction_src = vault_root
        .join(&config.csnotes_dir)
        .join("instructions")
        .join(src_filename);
    let synthesis_src = config.synthesis_md_path(vault_root);
    let report_schema_src = config.report_schema_path(vault_root);

    if instruction_src.exists() {
        fs::copy(&instruction_src, workspace_root.join(dest_name))
            .with_context(|| format!("copying {}", instruction_src.display()))?;
    } else {
        // Write a minimal stub so the session can proceed
        fs::write(
            workspace_root.join(dest_name),
            "# csnotes session\n\nNo instruction file found. \
             Run `csnotes init` to create one.\n",
        )?;
    }

    if synthesis_src.exists() {
        fs::copy(&synthesis_src, workspace_root.join("synthesis.md"))
            .with_context(|| format!("copying {}", synthesis_src.display()))?;
    }

    if report_schema_src.exists() {
        fs::copy(&report_schema_src, workspace_root.join("report_schema.md"))
            .with_context(|| format!("copying {}", report_schema_src.display()))?;
    }

    Ok(())
}

// ── Workspace hooks ───────────────────────────────────────────────────────────

/// Python guard script injected into every workspace as a Claude Code
/// PreToolUse hook.  Blocks destructive Bash commands that would bypass the
/// CLI's structural-op system (mv, rm, sed -i, etc.).
const HOOK_GUARD_SCRIPT: &str = r#"#!/usr/bin/env python3
"""csnotes workspace guard — PreToolUse hook for the Bash tool.

Blocks shell commands that would restructure or destroy note files without
going through the csnotes structural-op system.  The CLI owns file layout;
Claude declares ops, it does not execute moves or deletes directly.

Exit 0 = allow.  Exit 2 = block (Claude sees stderr as the reason).
"""
import json
import re
import shlex
import sys


BLOCKED = [
    # mv on .md files or _synthetic/ paths
    (
        r'\bmv\b[^\n]*(?:\.md\b|/_synthetic\b|_synthetic/)',
        "Do not use mv on .md files or _synthetic/ paths.\n"
        "Declare a structural op (rename_atomic, move_atomic, rename_topic, etc.)\n"
        "in _session_report.json — the CLI executes all file moves.",
    ),
    # rm on .md files — path must be a single token (no spaces) to avoid false-
    # positives on prose like "rm on a .md".  _journal/ is exempt: those files
    # are AI-written scratch, not vault-tracked notes.
    (
        r'\brm\b(?:\s+-\w+)*\s+(?![^\n]*_journal/)(?:[^\s\n]|\\ )+\.md\b',
        "Do not use rm on .md files.\n"
        "Note removal must be declared as a structural op so the CLI can\n"
        "update wikilinks and maintain vault consistency.\n"
        "Exception: files under _journal/ (AI-written, not vault-tracked)\n"
        "may be removed freely.",
    ),
    # rmdir or rm -r/-rf on _synthetic/ subdirectories
    (
        r'\brmdir\b[^\n]*_synthetic\b|\brm\b\s+-[rf]{1,2}\s+[^\n]*_synthetic\b',
        "Do not rmdir or rm -rf _synthetic/ subdirectories.\n"
        "Topic folder restructuring is handled by CLI structural ops\n"
        "(demote_topic, merge_topics, etc.).",
    ),
    # git mv (moves files and updates git index, same problem as mv)
    (
        r'\bgit\s+mv\b',
        "Do not use git mv.\n"
        "Declare rename_atomic or move_atomic in _session_report.json instead.",
    ),
]

IN_PLACE_GUIDANCE = (
    "Do not edit files in-place with {tool} -i.\n"
    "Use the Edit tool to modify file content so changes are tracked.\n"
    "(Read-only use such as `{tool} -n 10,20p file` is fine.)"
)

# Short-option cluster containing `i`: -i, -i.bak, -ni, -Ei, -pi, -pie, ...
_IN_PLACE_SHORT = re.compile(r'^-[A-Za-z]*i')
# Separators that end one simple command and start another.
_SEPARATORS = {"|", "||", "&", "&&", ";", "(", ")", "\n"}


def in_place_editor(command):
    """Return 'sed' or 'perl' if the command runs one of them with an
    in-place flag, else None.

    Only the arguments of the sed/perl invocation itself are inspected, so
    `sed -n 5p f | grep -i x` and filenames containing `-i-` are allowed.
    If the command can't be tokenized (unbalanced quotes), fall back to a
    conservative regex so the guard fails closed.
    """
    try:
        lexer = shlex.shlex(command, posix=True, punctuation_chars=";&|()")
        lexer.whitespace_split = True
        tokens = list(lexer)
    except ValueError:
        if re.search(r'\b(?:sed|perl)\b[^\n]*(?:--in-place|\s-[A-Za-z]*i)', command):
            return "sed" if re.search(r'\bsed\b', command) else "perl"
        return None

    tool = None
    for tok in tokens:
        if tok in _SEPARATORS:
            tool = None
            continue
        name = tok.rsplit("/", 1)[-1]
        if name in ("sed", "gsed", "perl"):
            tool = "perl" if name == "perl" else "sed"
            continue
        if tool is None:
            continue
        if tok == "--":
            tool = None  # end of options
        elif tok.startswith("--in-place"):
            return tool
        elif not tok.startswith("--") and _IN_PLACE_SHORT.match(tok):
            return tool
    return None


def block(guidance):
    print(
        f"csnotes workspace guard — BLOCKED\n\n{guidance}\n\n"
        "Run `csnotes check` to validate the workspace, or exit the\n"
        "session and re-enter with `csnotes recover --resume`.",
        file=sys.stderr,
    )
    sys.exit(2)


def main():
    try:
        data = json.load(sys.stdin)
    except Exception:
        sys.exit(0)  # unparseable input — let it through

    command = data.get("tool_input", {}).get("command", "")

    for pattern, guidance in BLOCKED:
        if re.search(pattern, command):
            block(guidance)

    tool = in_place_editor(command)
    if tool:
        block(IN_PLACE_GUIDANCE.format(tool=tool))

    sys.exit(0)


if __name__ == "__main__":
    main()
"#;

/// Write `.claude/settings.json` (PreToolUse hook config) and the companion
/// Python guard script into the workspace.  Called once at assemble time.
fn write_workspace_hooks(workspace_root: &Path) -> Result<()> {
    let claude_dir = workspace_root.join(".claude");
    let hooks_dir = claude_dir.join("hooks");
    fs::create_dir_all(&hooks_dir).context("creating .claude/hooks/")?;

    // Guard script
    let script_path = hooks_dir.join("csnotes_guard.py");
    fs::write(&script_path, HOOK_GUARD_SCRIPT)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))?;
    }

    // Use the absolute script path so the hook survives `cd` inside the
    // Bash tool — relative paths break as soon as cwd drifts from the
    // workspace root.  The hook command runs through a shell and the default
    // macOS workspace dir is under `Application Support`, so the path must
    // be quoted: unquoted, python3 gets a truncated path, exits 2 ("can't
    // open file"), and Claude Code reads exit 2 as "block" — every Bash call
    // in the session is denied.
    let abs_script = shell_quote(
        script_path
            .to_str()
            .context("workspace path is not valid UTF-8")?,
    );
    let settings = serde_json::json!({
        "hooks": {
            "PreToolUse": [
                {
                    "matcher": "Bash",
                    "hooks": [
                        {
                            "type": "command",
                            "command": format!("python3 {abs_script}")
                        }
                    ]
                }
            ]
        }
    });
    fs::write(
        claude_dir.join("settings.json"),
        serde_json::to_string_pretty(&settings)?,
    )?;

    Ok(())
}

/// Quote `s` as a single POSIX shell word.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

// ── XML wrapping ──────────────────────────────────────────────────────────────

/// Wrap file content in an XML tag with attributes.
pub fn xml_wrap(content: &str, tag: &str, attrs: &[(&str, &str)]) -> String {
    let attr_str: String = attrs
        .iter()
        .map(|(k, v)| format!(" {}=\"{}\"", k, v))
        .collect();
    format!("<{}{}>\n{}\n</{}>", tag, attr_str, content, tag)
}

fn wrap_session_inputs(
    vault_root: &Path,
    entry: &SessionEntry,
    workspace_root: &Path,
    max_images: usize,
) -> Result<()> {
    let course = &entry.course;
    let date = entry.date.to_string();

    // Raw notes
    let raw_path = vault_root.join(&entry.raw_note);
    if raw_path.exists() {
        let content = crate::frontmatter::read_note(&raw_path)?;
        let wrapped = xml_wrap(
            &content,
            "raw_student_notes",
            &[("course", course), ("date", &date)],
        );
        let dest = workspace_root.join(format!("input_raw_{}.md", sanitise(&entry.raw_note)));
        fs::write(&dest, wrapped)?;
        make_readonly(&dest)?;
    }

    // Recording exports
    for export in &entry.recording_exports {
        let src = vault_root.join(&export.path);
        if !src.exists() {
            continue;
        }
        let content = crate::frontmatter::read_note(&src)?;
        let tag = match export.kind {
            crate::manifest::RecordingKind::Transcript => "recording_transcript",
            crate::manifest::RecordingKind::Summary => "recording_summary",
            crate::manifest::RecordingKind::Mindmap => "recording_mindmap",
            _ => "recording_export",
        };
        let wrapped = xml_wrap(&content, tag, &[("course", course), ("date", &date)]);
        let dest = workspace_root.join(format!("input_{}.md", sanitise(&export.path)));
        fs::write(&dest, wrapped)?;
        make_readonly(&dest)?;
    }

    // Artifacts — slide formats (PDF/PPTX) are extracted via the slides
    // pipeline (visual slides get images under `_images/`); image files are
    // copied to `_images/` with a pointer input; other text-readable formats
    // are wrapped directly; remaining binary files are silently skipped.
    for artifact in &entry.artifacts {
        let src = vault_root.join(&artifact.path);
        if !src.exists() {
            continue;
        }
        let mut ext = src
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        // A photo saved under a document name: handle it as the image it is.
        if let Some(real) = misnamed_image(&src, &ext, &artifact.path, "including it as an image") {
            ext = real.to_string();
        }

        // ── Slide extraction for binary presentation formats ──────────────
        if ext == "pdf" || ext == "pptx" {
            let stem = sanitise(&artifact.path);
            let images = SlideImages::Visual {
                workspace_root,
                stem: &stem,
                max_images,
            };
            match extract_slides_to_markdown(&src, &ext, images) {
                Ok(extracted) => {
                    let wrapped = xml_wrap(
                        &extracted.markdown,
                        "lecture_slides",
                        &[
                            ("course", course.as_str()),
                            ("date", date.as_str()),
                            ("format", ext.as_str()),
                        ],
                    );
                    let dest =
                        workspace_root.join(format!("input_{}.md", sanitise(&artifact.path)));
                    fs::write(&dest, wrapped)?;
                    make_readonly(&dest)?;
                }
                Err(e) => {
                    crate::ui::warn_line(format!(
                        "warning: slide extraction skipped for '{}': {}",
                        artifact.path, e
                    ));
                }
            }
            continue;
        }

        if crate::slides::VIEWABLE_IMAGE_EXTENSIONS.contains(&ext.as_str()) {
            copy_image_artifact(
                &src,
                &artifact.path,
                &ext,
                course,
                &date,
                workspace_root,
                max_images,
            )?;
            continue;
        }

        if !is_text_artifact_ext(&ext) {
            continue;
        }
        let content = crate::frontmatter::read_note(&src)?;
        let (tag, extra_attrs);
        let file_name = Path::new(&artifact.path)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        match artifact.kind {
            crate::manifest::ArtifactKind::Slides => {
                tag = "lecture_slides";
                extra_attrs = vec![("course", course.as_str()), ("date", date.as_str())];
            }
            crate::manifest::ArtifactKind::Code => {
                tag = "instructor_code_sample";
                extra_attrs = vec![("file", &file_name), ("course", course), ("date", &date)];
            }
            _ => {
                tag = "artifact";
                extra_attrs = vec![("course", course.as_str()), ("date", date.as_str())];
            }
        }
        let wrapped = xml_wrap(&content, tag, &extra_attrs);
        let dest = workspace_root.join(format!("input_{}.md", sanitise(&artifact.path)));
        fs::write(&dest, wrapped)?;
        make_readonly(&dest)?;
    }

    Ok(())
}

/// Processed sessions of `course`, newest first.  Course-review inputs are
/// wrapped in this order so the per-workspace image cap goes to the most
/// recent lectures; an older deck loses its images before a newer one does.
fn course_sessions_newest_first<'a>(manifest: &'a Manifest, course: &str) -> Vec<&'a SessionEntry> {
    use crate::manifest::SessionStatus;
    let mut sessions: Vec<&SessionEntry> = manifest
        .sessions
        .values()
        .filter(|e| e.course == course && e.status == SessionStatus::Processed)
        .collect();
    sessions.sort_by_key(|e| std::cmp::Reverse(e.date));
    sessions
}

/// Walk a resource directory and copy each `.md` note into the workspace,
/// XML-wrapped as `<resource_note>`. Notes are sorted by frontmatter `date:`
/// field first, then by filename. Each file becomes a read-only workspace input.
fn copy_resource_notes_to_workspace(
    vault_root: &Path,
    resources_dir: &str,
    resource_id: &str,
    workspace_root: &Path,
) -> Result<()> {
    let resource_path = vault_root.join(resources_dir).join(resource_id);
    if !resource_path.exists() {
        return Ok(());
    }

    #[derive(serde::Deserialize, Default)]
    struct ResourceNoteFrontmatter {
        date: Option<chrono::NaiveDate>,
    }

    // Collect notes with their sort keys.
    let mut notes: Vec<(Option<chrono::NaiveDate>, std::path::PathBuf)> = Vec::new();
    for entry in walkdir::WalkDir::new(&resource_path)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
    {
        let path = entry.path().to_path_buf();
        if path.extension().and_then(|x| x.to_str()) != Some("md") {
            continue;
        }
        let date = crate::frontmatter::read_note(&path)
            .ok()
            .and_then(|content| {
                crate::frontmatter::split_frontmatter(&content)
                    .and_then(|(yaml, _)| serde_yml::from_str::<ResourceNoteFrontmatter>(yaml).ok())
                    .and_then(|fm| fm.date)
            });
        notes.push((date, path));
    }

    // Sort: dated notes first (ascending), undated notes after (sorted by path).
    notes.sort_by(
        |(date_a, path_a), (date_b, path_b)| match (date_a, date_b) {
            (Some(a), Some(b)) => a.cmp(b).then_with(|| path_a.cmp(path_b)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => path_a.cmp(path_b),
        },
    );

    for (date, path) in notes {
        let content = crate::frontmatter::read_note(&path)?;
        let file_stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("note");
        let date_attr = date.map(|d| d.to_string()).unwrap_or_default();
        let attrs: Vec<(&str, &str)> = vec![
            ("resource", resource_id),
            ("file", file_stem),
            ("date", &date_attr),
        ];
        let wrapped = xml_wrap(&content, "resource_note", &attrs);
        let safe_id = sanitise(resource_id);
        let dest = workspace_root.join(format!(
            "resource_note_{}_{}.md",
            safe_id,
            sanitise(file_stem)
        ));
        fs::write(&dest, wrapped)?;
        make_readonly(&dest)?;
    }

    Ok(())
}

/// Copy relevant source files into `{workspace}/sources/{source_id}.md`.
///
/// For Session scope: all non-Textbook sources, plus Textbooks that are either
/// untagged (`courses` empty) or tagged with the session's course.
/// For Topic scope: all sources (no course filter available).
// ── Sidecar JSON types ────────────────────────────────────────────────────────

#[derive(serde::Deserialize)]
struct SidecarLineRange {
    start: usize,
    end: usize,
}

#[derive(serde::Deserialize)]
struct SidecarSummary {
    user_query: String,
    assistant_response: String,
    key_takeaway: String,
}

#[derive(serde::Deserialize)]
struct SidecarTurn {
    turn_index: usize,
    line_range: SidecarLineRange,
    prompt_preview: String,
    summary: SidecarSummary,
    #[serde(default)]
    concepts_discussed: Vec<String>,
}

#[derive(serde::Deserialize)]
struct ConversationSidecar {
    word_count: usize,
    total_turns: usize,
    overall_summary: String,
    #[serde(default)]
    global_tags: Vec<String>,
    turns: Vec<SidecarTurn>,
}

/// Metadata extracted from a `.json` sidecar, threaded to `write_sources_index`.
struct SidecarMeta {
    word_count: usize,
    total_turns: usize,
    overall_summary: String,
}

// ── Source file writing ───────────────────────────────────────────────────────

/// For Source scope: only the explicitly listed source IDs.
fn copy_sources_to_workspace(
    vault_root: &Path,
    manifest: &Manifest,
    scope: &WorkspaceScope,
    active_courses: &[String],
    workspace_root: &Path,
    max_images: usize,
) -> Result<HashMap<String, SidecarMeta>> {
    let ids: Vec<&str> = sources_for_scope(manifest, scope, active_courses);
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let sources_dir = workspace_root.join("sources");
    fs::create_dir_all(&sources_dir)?;
    let render_scans_into =
        matches!(scope, WorkspaceScope::Source { .. }).then_some((workspace_root, max_images));
    let mut sidecars: HashMap<String, SidecarMeta> = HashMap::new();
    for source_id in ids {
        if let Some(entry) = manifest.sources.get(source_id) {
            if let Some(meta) = write_source_file(
                vault_root,
                source_id,
                entry,
                &sources_dir,
                render_scans_into,
            )? {
                sidecars.insert(source_id.to_string(), meta);
            }
        }
    }
    Ok(sidecars)
}

/// Write one source file into `sources_dir/{source_id}.md`, XML-wrapped.
///
/// For `AiConversation` sources that have a companion `{stem}.json` sidecar in
/// the vault, also renders a markdown index into `sources_dir/{source_id}_index.md`
/// so the AI agent can navigate the conversation turn-by-turn without loading
/// the full file. Returns `Some(SidecarMeta)` when a sidecar was written.
///
/// `render_scans_into` is the workspace root and image cap when a scanned
/// PDF's pages should be rendered as images (see `SlideImages::ScansOnly`),
/// `None` otherwise.
fn write_source_file(
    vault_root: &Path,
    source_id: &str,
    entry: &SourceEntry,
    sources_dir: &Path,
    render_scans_into: Option<(&Path, usize)>,
) -> Result<Option<SidecarMeta>> {
    use crate::manifest::SourceKind;
    let src = vault_root.join(&entry.path);
    if !src.exists() {
        return Ok(None);
    }

    // PDF/PPTX sources: extract slide content to markdown, then XML-wrap.
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    // Sources have no image path; say what the file really is instead of
    // passing on the extractor's parse errors.
    if misnamed_image(&src, &ext, source_id, "skipping this source").is_some() {
        return Ok(None);
    }
    if ext == "pdf" || ext == "pptx" {
        // Page images only for scans, and only when this source is the one
        // being processed: in a session or course workspace an exam's pages
        // would crowd out the lecture slides' share of the image cap.
        let stem = sanitise(source_id);
        let images = match render_scans_into {
            Some((workspace_root, max_images)) => SlideImages::ScansOnly {
                workspace_root,
                stem: &stem,
                max_images,
            },
            None => SlideImages::Off,
        };
        match extract_slides_to_markdown(&src, &ext, images) {
            Ok(extracted) => {
                let kind_str = entry.kind.as_str();
                let markdown = if extracted.scanned {
                    format!(
                        "{}\n\n{}",
                        scanned_source_note(source_id, render_scans_into.is_some()),
                        extracted.markdown
                    )
                } else {
                    extracted.markdown
                };
                let wrapped = xml_wrap(
                    &markdown,
                    "source",
                    &[
                        ("id", source_id),
                        ("kind", kind_str),
                        ("format", ext.as_str()),
                    ],
                );
                let dest = sources_dir.join(format!("{}.md", source_id));
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&dest, wrapped)?;
                make_readonly(&dest)?;
            }
            Err(e) => {
                crate::ui::warn_line(format!(
                    "warning: slide extraction skipped for source '{}': {}",
                    source_id, e
                ));
            }
        }
        return Ok(None);
    }

    if ext == "docx" {
        match crate::slides::extract_docx(&src) {
            Ok(markdown) => {
                let kind_str = entry.kind.as_str();
                let wrapped = xml_wrap(
                    &markdown,
                    "source",
                    &[("id", source_id), ("kind", kind_str), ("format", "docx")],
                );
                let dest = sources_dir.join(format!("{}.md", source_id));
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&dest, wrapped)?;
                make_readonly(&dest)?;
            }
            Err(e) => {
                crate::ui::warn_line(format!(
                    "warning: DOCX extraction skipped for source '{}': {}",
                    source_id, e
                ));
            }
        }
        return Ok(None);
    }

    let content = crate::frontmatter::read_note(&src)?;
    let kind_str = entry.kind.as_str();
    let wrapped = xml_wrap(&content, "source", &[("id", source_id), ("kind", kind_str)]);
    let dest = sources_dir.join(format!("{}.md", source_id));
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&dest, wrapped)?;
    make_readonly(&dest)?;

    if entry.kind == SourceKind::AiConversation {
        let json_path = src.with_extension("json");
        if json_path.exists() {
            let json_bytes = fs::read(&json_path)?;
            if let Ok(sidecar) = serde_json::from_slice::<ConversationSidecar>(&json_bytes) {
                let md = render_sidecar_md(source_id, &sidecar);
                let sidecar_dest = sources_dir.join(format!("{}_index.md", source_id));
                if let Some(parent) = sidecar_dest.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&sidecar_dest, md)?;
                make_readonly(&sidecar_dest)?;
                return Ok(Some(SidecarMeta {
                    word_count: sidecar.word_count,
                    total_turns: sidecar.total_turns,
                    overall_summary: sidecar.overall_summary,
                }));
            }
        }
    }
    Ok(None)
}

/// Render a `ConversationSidecar` as a workspace-readable markdown document.
fn render_sidecar_md(source_id: &str, s: &ConversationSidecar) -> String {
    let mut out = format!("# Conversation Index: {}\n\n", source_id);
    out.push_str(&format!(
        "**Length:** ~{} words · **Turns:** {}  \n",
        s.word_count, s.total_turns
    ));
    out.push_str(&format!("**Summary:** {}  \n", s.overall_summary));
    if !s.global_tags.is_empty() {
        out.push_str(&format!("**Tags:** {}  \n", s.global_tags.join(", ")));
    }
    out.push_str(&format!("\nFull source: `{}.md`\n", source_id));

    for turn in &s.turns {
        out.push_str(&format!(
            "\n## Turn {} (lines {}–{})\n\n",
            turn.turn_index, turn.line_range.start, turn.line_range.end
        ));
        out.push_str(&format!("**Prompt:** {}  \n", turn.prompt_preview));
        out.push_str(&format!("**Query:** {}  \n", turn.summary.user_query));
        out.push_str(&format!(
            "**Response:** {}  \n",
            turn.summary.assistant_response
        ));
        out.push_str(&format!("**Takeaway:** {}  \n", turn.summary.key_takeaway));
        if !turn.concepts_discussed.is_empty() {
            out.push_str(&format!(
                "**Concepts:** {}  \n",
                turn.concepts_discussed.join(", ")
            ));
        }
    }
    out
}

/// Write `_sources_index.md` listing every source present in this workspace.
/// `sidecars` maps source IDs to metadata for AI conversations that have an
/// ingested `.json` sidecar; their entries are annotated with summary, word
/// count, and a pointer to the rendered sidecar index.
fn write_sources_index(
    manifest: &Manifest,
    scope: &WorkspaceScope,
    active_courses: &[String],
    workspace_root: &Path,
    sidecars: &HashMap<String, SidecarMeta>,
) -> Result<()> {
    let ids: Vec<&str> = sources_for_scope(manifest, scope, active_courses);
    let mut out = String::from("# Sources Index\n\n");
    if ids.is_empty() {
        out.push_str("_No sources registered for this session._\n");
    } else {
        out.push_str(
            "Source files are in `sources/`. \
             Consult this index to identify relevant sources; \
             read source files only when you need them.\n\n",
        );
        for source_id in &ids {
            if let Some(entry) = manifest.sources.get(*source_id) {
                out.push_str(&format!("- **{}** ({})", source_id, entry.kind.as_str()));
                if !entry.courses.is_empty() {
                    out.push_str(&format!(" | courses: {}", entry.courses.join(", ")));
                }
                if let Some(meta) = sidecars.get(*source_id) {
                    // Prefer the richer summary from the JSON sidecar.
                    out.push_str(&format!(" — {}", meta.overall_summary));
                    if !entry.tags.is_empty() {
                        out.push_str(&format!(" [{}]", entry.tags.join(", ")));
                    }
                    out.push_str(&format!(
                        " _(~{} words, {} turns — see `{}_index.md`)_",
                        meta.word_count, meta.total_turns, source_id
                    ));
                } else {
                    if let Some(ref summary) = entry.summary {
                        out.push_str(&format!(" — {}", summary));
                    }
                    if !entry.tags.is_empty() {
                        out.push_str(&format!(" [{}]", entry.tags.join(", ")));
                    }
                }
                out.push('\n');
            }
        }
    }
    fs::write(workspace_root.join("_sources_index.md"), out)?;
    Ok(())
}

/// Returns the source IDs that belong in a workspace for the given scope.
/// Source IDs to include for `scope`.  Staged sources are never included
/// (except when named explicitly).  Session/course scopes filter by course
/// tag; course-less scopes (topic, resource) leave out dormant sources —
/// those tagged only with courses no longer in `active_courses`.
fn sources_for_scope<'a>(
    manifest: &'a Manifest,
    scope: &'a WorkspaceScope,
    active_courses: &[String],
) -> Vec<&'a str> {
    use crate::manifest::SourceStatus;
    match scope {
        WorkspaceScope::Source { source_ids } => source_ids
            .iter()
            .filter(|id| {
                manifest
                    .sources
                    .get(id.as_str())
                    .map(|e| e.status != SourceStatus::Staged)
                    .unwrap_or(true)
            })
            .map(|s| s.as_str())
            .collect(),
        WorkspaceScope::Session { session_id } => {
            let session_course = manifest
                .sessions
                .get(session_id)
                .map(|e| e.course.as_str())
                .unwrap_or("");
            manifest
                .sources
                .iter()
                .filter(|(_, e)| {
                    e.status != SourceStatus::Staged && source_visible_for_course(e, session_course)
                })
                .map(|(id, _)| id.as_str())
                .collect()
        }
        WorkspaceScope::MultiSession { session_ids } => {
            let courses: Vec<&str> = session_ids
                .iter()
                .filter_map(|id| {
                    manifest
                        .sessions
                        .get(id.as_str())
                        .map(|e| e.course.as_str())
                })
                .collect();
            manifest
                .sources
                .iter()
                .filter(|(_, e)| {
                    e.status != SourceStatus::Staged
                        && courses.iter().any(|c| source_visible_for_course(e, c))
                })
                .map(|(id, _)| id.as_str())
                .collect()
        }
        WorkspaceScope::Topic { .. } | WorkspaceScope::Resource { .. } => manifest
            .sources
            .iter()
            .filter(|(_, e)| e.status != SourceStatus::Staged && !e.is_dormant(active_courses))
            .map(|(id, _)| id.as_str())
            .collect(),
        WorkspaceScope::Course { course } => manifest
            .sources
            .iter()
            .filter(|(_, e)| {
                e.status != SourceStatus::Staged && source_visible_for_course(e, course)
            })
            .map(|(id, _)| id.as_str())
            .collect(),
    }
}

/// A source is visible for a given course when it is untagged or lists that
/// course.  Applies to every source kind (AI conversations included).
fn source_visible_for_course(entry: &SourceEntry, course: &str) -> bool {
    entry.visible_for_course(course)
}

// ── Vault file index ──────────────────────────────────────────────────────────

/// A single vault file that can be wikilinked from synthetic notes.
pub struct VaultFile {
    /// Vault-root-relative path without extension, original casing.
    /// e.g. `"AI-Conversations/Claude/Java-boxed-primitives"`
    pub rel_path: String,
    /// Bare filename without extension, original casing.
    /// e.g. `"Java-boxed-primitives"`
    pub stem: String,
}

/// Walk the vault for `.md` files that live outside the internal csnotes
/// directories (`_synthetic/`, `_generated/`, `_csnotes/`) and are therefore
/// invisible to the workspace.  Two artefacts are produced:
///
/// 1. `_vault_stems.json` in the workspace root — a JSON array of lowercased
///    stem and path identifiers consumed by `load_vault_stems` in `audit.rs`.
/// 2. The returned `Vec<VaultFile>` used to build the human-readable section
///    in `_session.md` so Claude knows what it can link to.
fn write_vault_stems(
    vault_root: &Path,
    config: &VaultConfig,
    workspace_root: &Path,
) -> Result<Vec<VaultFile>> {
    let excluded: &[&str] = &[
        config.synthetic_dir.as_str(),
        config.generated_dir.as_str(),
        config.csnotes_dir.as_str(),
    ];

    let mut files: Vec<VaultFile> = Vec::new();
    let mut stems_json: Vec<String> = Vec::new();

    for entry in walkdir::WalkDir::new(vault_root)
        .min_depth(1)
        .into_iter()
        .filter_entry(|e| {
            if e.file_type().is_dir() {
                let name = e.file_name().to_str().unwrap_or("");
                // Top-level: skip internal csnotes dirs and snapshot dirs.
                if e.depth() == 1 && (excluded.contains(&name) || name.starts_with("_synthetic_")) {
                    return false;
                }
                // Any depth: skip dirs named in sources_ignore_dirs so that
                // generator scripts / instruction subdirs inside sources/ (or
                // anywhere else in the vault) don't pollute the link index.
                if config.sources_ignore_dirs.iter().any(|ig| ig == name) {
                    return false;
                }
            }
            true
        })
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "md"))
    {
        let rel_path_buf = entry
            .path()
            .strip_prefix(vault_root)
            .unwrap_or(entry.path());
        let rel_path = rel_path_buf
            .with_extension("")
            .to_string_lossy()
            .to_string();
        let stem = rel_path_buf
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();

        // Both forms go into the JSON so the checker accepts either link style.
        stems_json.push(rel_path.to_lowercase());
        stems_json.push(stem.to_lowercase());

        files.push(VaultFile { rel_path, stem });
    }

    // Deduplicate (bare stem duplicates are common when many dirs are present).
    stems_json.sort_unstable();
    stems_json.dedup();

    let json = serde_json::to_string(&stems_json)?;
    fs::write(workspace_root.join("_vault_stems.json"), json)
        .context("writing _vault_stems.json")?;

    Ok(files)
}

// ── _session.md rendering ─────────────────────────────────────────────────────

fn render_session_md(
    params: &WorkspaceParams<'_>,
    workspace_root: &Path,
    vault_files: &[VaultFile],
) -> Result<()> {
    let mut out = String::new();

    // Header
    match &params.scope {
        WorkspaceScope::Session { session_id } => {
            out.push_str(&format!("# Session Briefing — {}\n\n", session_id));
            let entry = params.manifest.sessions.get(session_id);
            out.push_str("## Scope\n");
            if let Some(e) = entry {
                out.push_str(&format!("- Course: {}\n", e.course));
                out.push_str(&format!("- Date: {}\n", e.date));
            }
            out.push_str(&format!("- Sessions being processed: {}\n", session_id));
            out.push_str(&format!("- run_id: `{}`\n\n", params.run_id));

            // Inputs
            out.push_str("## Inputs in This Workspace\n");
            if let Some(e) = entry {
                out.push_str("- Raw notes: `<raw_student_notes>` tag\n");
                if e.recording_missing {
                    out.push_str(
                        "- Recording: **not available** — synthesise from raw notes only\n",
                    );
                } else if e.recording_exports.is_empty() {
                    out.push_str("- Recording: none\n");
                } else {
                    let kinds: Vec<_> = e
                        .recording_exports
                        .iter()
                        .map(|p| format!("{:?}", p.kind).to_lowercase())
                        .collect();
                    out.push_str(&format!("- Recording: {}\n", kinds.join(", ")));
                }
                if e.artifacts.is_empty() {
                    out.push_str("- Artifacts: none\n");
                } else {
                    let names: Vec<_> = e
                        .artifacts
                        .iter()
                        .map(|a| {
                            Path::new(&a.path)
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .to_string()
                        })
                        .collect();
                    out.push_str(&format!("- Artifacts: {}\n", names.join(", ")));
                }
            }
            out.push('\n');
        }
        WorkspaceScope::MultiSession { session_ids } => {
            let n = session_ids.len();
            out.push_str(&format!("# Session Briefing — {} sessions\n\n", n));
            out.push_str("## Scope\n");
            out.push_str(&format!(
                "- Sessions being processed: {}\n",
                session_ids.join(", ")
            ));
            out.push_str(&format!("- run_id: `{}`\n\n", params.run_id));

            // Provide the exact scope block so the AI can copy it verbatim.
            // This overrides the single-session example in report_schema.md.
            let sessions_json = session_ids
                .iter()
                .map(|id| format!("\"{}\"", id))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(
                "**Copy this scope block verbatim into your report** \
                          (do not substitute a single session ID):\n\
                          ```json\n\"scope\": {\n  \"kind\": \"mixed\",\n  \
                          \"sessions\": [",
            );
            out.push_str(&sessions_json);
            out.push_str("],\n  \"sources\": []\n}\n```\n\n");

            out.push_str("## Inputs in This Workspace\n");
            for session_id in session_ids {
                if let Some(e) = params.manifest.sessions.get(session_id) {
                    out.push_str(&format!("\n### {} ({})\n", session_id, e.date));
                    out.push_str("- Raw notes: `<raw_student_notes>` tag\n");
                    if e.recording_missing {
                        out.push_str(
                            "- Recording: **not available** — synthesise from raw notes only\n",
                        );
                    } else if e.recording_exports.is_empty() {
                        out.push_str("- Recording: none\n");
                    } else {
                        let kinds: Vec<_> = e
                            .recording_exports
                            .iter()
                            .map(|p| format!("{:?}", p.kind).to_lowercase())
                            .collect();
                        out.push_str(&format!("- Recording: {}\n", kinds.join(", ")));
                    }
                    if e.artifacts.is_empty() {
                        out.push_str("- Artifacts: none\n");
                    } else {
                        let names: Vec<_> = e
                            .artifacts
                            .iter()
                            .map(|a| {
                                Path::new(&a.path)
                                    .file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                                    .to_string()
                            })
                            .collect();
                        out.push_str(&format!("- Artifacts: {}\n", names.join(", ")));
                    }
                }
            }
            out.push('\n');
        }
        WorkspaceScope::Source { source_ids } => {
            let title = if source_ids.len() == 1 {
                format!("# Source Briefing — {}\n\n", source_ids[0])
            } else {
                "# Source Briefing\n\n".to_string()
            };
            out.push_str(&title);
            out.push_str("## Scope\n");
            for id in source_ids {
                if let Some(e) = params.manifest.sources.get(id) {
                    out.push_str(&format!("- Source: {} ({})\n", id, e.kind.as_str()));
                } else {
                    out.push_str(&format!("- Source: {}\n", id));
                }
            }
            out.push_str(&format!("- run_id: `{}`\n\n", params.run_id));
        }
        WorkspaceScope::Topic { topic } => {
            let today = chrono::Local::now().format("%Y-%m-%d");
            out.push_str(&format!("# Study Session — {}\n\n", topic));
            out.push_str("## Scope\n");
            out.push_str(&format!("- Topic: {}\n", topic));
            out.push_str("- Mode: study/review (no new session input)\n");
            out.push_str(&format!("- run_id: `{}`\n", params.run_id));
            out.push_str(&format!(
                "- Journal entry path (optional): `_journal/topics/{}/review-{}.md`\n\n",
                topic, today
            ));
        }
        WorkspaceScope::Course { course } => {
            use crate::manifest::SessionStatus;
            let today = chrono::Local::now().format("%Y-%m-%d");
            out.push_str(&format!("# Course Workspace — {}\n\n", course));
            out.push_str("## Scope\n");
            out.push_str(&format!("- Course: {}\n", course));
            out.push_str("- Mode: course review (all processed sessions + course sources)\n");
            let mut sessions: Vec<_> = params
                .manifest
                .sessions
                .iter()
                .filter(|(_, e)| &e.course == course && e.status == SessionStatus::Processed)
                .collect();
            sessions.sort_by_key(|(_, e)| e.date);
            if sessions.is_empty() {
                out.push_str("- Sessions: none\n");
            } else {
                let ids: Vec<&str> = sessions.iter().map(|(id, _)| id.as_str()).collect();
                out.push_str(&format!("- Sessions included: {}\n", ids.join(", ")));
            }
            out.push_str(&format!("- run_id: `{}`\n", params.run_id));
            out.push_str(&format!(
                "- Journal entry path: `_journal/{}/review-{}.md`\n\n",
                course, today
            ));
        }
        WorkspaceScope::Resource { resource_id } => {
            let today = chrono::Local::now().format("%Y-%m-%d");
            out.push_str(&format!("# Resource Workspace — {}\n\n", resource_id));
            out.push_str("## Scope\n");
            out.push_str(&format!("- Resource: {}\n", resource_id));
            if let Some(entry) = params.manifest.resources.get(resource_id) {
                out.push_str(&format!("- Kind: {}\n", entry.kind.as_str()));
            }
            out.push_str("- Mode: resource review (synthesis primary; journal optional)\n");
            out.push_str(&format!("- run_id: `{}`\n", params.run_id));
            out.push_str(&format!(
                "- Journal entry path (optional): `_journal/resources/{}/review-{}.md`\n\n",
                resource_id, today
            ));
        }
    }

    let image_count = count_workspace_images(workspace_root);
    if image_count > 0 {
        out.push_str("## Images\n");
        out.push_str(&format!(
            "- {} image(s) in `{}/` — mostly-visual slides, scanned source pages and image artifacts. \
             Slides marked `_[Mostly visual — view …]_` point at theirs; look before the debrief.\n\n",
            image_count,
            crate::slides::IMAGES_DIR
        ));
    }

    // Existing synthetic notes — per-topic with block IDs, pending sessions,
    // and topic-scoped flags inline.
    out.push_str("## Existing Synthetic Notes\n");
    out.push_str("_Block IDs listed per topic — reuse existing IDs; never duplicate._\n");

    let ws_synthetic = workspace_root.join(&params.config.synthetic_dir);
    // Collect all block IDs once, then bucket by topic for inline display.
    let all_block_ids = if ws_synthetic.exists() {
        collect_all_block_ids(&ws_synthetic)?
    } else {
        std::collections::HashMap::new()
    };

    let flag_store = FlagStore::load(&params.manifest.flags_path_absolute()).unwrap_or_default();

    if params.manifest.topics.is_empty() {
        out.push_str("\n_No synthetic notes yet._\n");
    } else {
        for (topic_name, topic) in &params.manifest.topics {
            out.push_str(&format!("\n### {}\n", topic_name));
            out.push_str(&format!("- Index: `{}`\n", topic.index_note));
            for atomic in &topic.atomic_notes {
                out.push_str(&format!("- Atomic: `{}`\n", atomic));
            }
            out.push_str(&format!(
                "- Last updated: {}\n",
                topic.last_updated.format("%Y-%m-%d")
            ));

            // Pending sessions (processed after this topic's last_updated).
            if !topic.pending_sessions.is_empty() {
                out.push_str(&format!(
                    "- ⚠ Pending sessions (processed after last update): {}\n",
                    topic.pending_sessions.join(", ")
                ));
            }

            // Block IDs belonging to this topic's folder.
            let topic_prefix = format!("{}/", topic_name);
            let mut topic_ids: Vec<(&String, &String)> = all_block_ids
                .iter()
                .filter(|(_, path)| {
                    // path is relative to _synthetic/, so strip the synthetic
                    // dir prefix to check the topic component.
                    let stripped =
                        path.trim_start_matches(&format!("{}/", params.config.synthetic_dir));
                    stripped.starts_with(&topic_prefix)
                })
                .collect();
            topic_ids.sort_by_key(|(id, _)| *id);
            if !topic_ids.is_empty() {
                out.push_str("- Block IDs:\n");
                for (id, path) in &topic_ids {
                    out.push_str(&format!("  - `^{}` in `{}`\n", id, path));
                }
            }

            // Open flags scoped to this topic.
            let topic_flags: Vec<_> = flag_store
                .open_for_topic(topic_name, &params.config.synthetic_dir)
                .collect();
            if !topic_flags.is_empty() {
                out.push_str("- Open flags:\n");
                for flag in topic_flags {
                    let anchor_suffix = flag
                        .anchor
                        .as_deref()
                        .map(|a| format!(" `^{}`", a))
                        .unwrap_or_default();
                    out.push_str(&format!(
                        "  - [{}] **{}**{}: {}\n",
                        flag.id,
                        flag.display_kind(),
                        anchor_suffix,
                        flag.message
                    ));
                }
            }
        }
    }

    // Resolved follow-ups — re-inject so the AI knows how past questions
    // were answered and can apply that context when writing notes.
    let follow_ups: Vec<_> = flag_store.resolved_with_follow_up().collect();
    if !follow_ups.is_empty() {
        out.push_str("\n## Resolved Follow-ups\n");
        out.push_str(
            "_These flags were resolved by the user; apply any corrections noted below._\n\n",
        );
        for flag in follow_ups {
            let path_note = flag
                .path
                .as_deref()
                .map(|p| format!(" (`{}`)", p))
                .unwrap_or_default();
            out.push_str(&format!(
                "- **{}**{}: {}\n",
                flag.display_kind(),
                path_note,
                flag.message
            ));
            if let Some(fu) = &flag.follow_up {
                out.push_str(&format!("  → Follow-up: {}\n", fu));
            }
        }
    }

    // Open flags not scoped to any specific topic (vault-wide actionable +
    // threads that don't belong to a known topic folder).
    out.push_str("\n## Open Flags (vault-wide)\n");
    {
        // Collect flags NOT already shown in the per-topic sections above.
        let known_topic_prefixes: Vec<String> = params
            .manifest
            .topics
            .keys()
            .map(|t| format!("_synthetic/{}/", t))
            .collect();
        let unscoped_actionable: Vec<_> = flag_store
            .open_actionable()
            .filter(|f| {
                f.path.as_deref().is_none_or(|p| {
                    !known_topic_prefixes
                        .iter()
                        .any(|prefix| p.starts_with(prefix))
                })
            })
            .collect();
        let unscoped_threads: Vec<_> = flag_store
            .open_threads()
            .filter(|f| {
                f.path.as_deref().is_none_or(|p| {
                    !known_topic_prefixes
                        .iter()
                        .any(|prefix| p.starts_with(prefix))
                })
            })
            .collect();
        if unscoped_actionable.is_empty() && unscoped_threads.is_empty() {
            out.push_str("_None._\n");
        }
        for flag in unscoped_actionable {
            out.push_str(&format!(
                "- [{}] **{}**: {}\n",
                flag.id,
                flag.display_kind(),
                flag.message
            ));
        }
        for flag in unscoped_threads {
            out.push_str(&format!(
                "- [{}] *{}*: {}\n",
                flag.id,
                flag.display_kind(),
                flag.message
            ));
        }
    }

    // Vault file index — files the AI can wikilink to outside _synthetic/.
    // Grouped by top-level directory for readability.
    out.push_str("\n## Other Vault Files\n");
    out.push_str(
        "_Files in this vault outside `_synthetic/` that you can wikilink from synthetic notes.\n\
         Both `[[stem]]` and `[[path/stem]]` forms resolve correctly.\n\
         Prefer `[[stem]]` for clarity; use the full path when the stem is ambiguous._\n",
    );

    if vault_files.is_empty() {
        out.push_str("\n_None._\n");
    } else {
        // Group by top-level directory (first path component).
        let mut by_dir: std::collections::BTreeMap<String, Vec<&VaultFile>> =
            std::collections::BTreeMap::new();
        for vf in vault_files {
            let dir = std::path::Path::new(&vf.rel_path)
                .parent()
                .and_then(|p| p.components().next())
                .map(|c| c.as_os_str().to_string_lossy().to_string())
                .unwrap_or_else(|| "(root)".to_string());
            by_dir.entry(dir).or_default().push(vf);
        }
        for (dir, files) in &by_dir {
            out.push_str(&format!("\n### {}\n", dir));
            for vf in files {
                out.push_str(&format!("- `[[{}]]` — `{}`\n", vf.stem, vf.rel_path));
            }
        }
    }

    out.push('\n');

    fs::write(workspace_root.join("_session.md"), out).context("writing _session.md")?;
    Ok(())
}

// ── Merge-back + snapshot ─────────────────────────────────────────────────────

/// Take a pre-merge snapshot of vault `_synthetic/`.
/// Returns the snapshot path.
pub fn take_snapshot(vault_root: &Path, synthetic_dir: &str, run_id: &str) -> Result<PathBuf> {
    let src = vault_root.join(synthetic_dir);
    let snapshot = vault_root.join(format!("_synthetic_snapshot_{}", run_id));
    if src.exists() {
        copy_dir(&src, &snapshot)?;
    } else {
        fs::create_dir_all(&snapshot)?;
    }
    Ok(snapshot)
}

/// Vault paths (relative to the synthetic root) that the session's structural
/// ops are allowed to remove: the source file or source topic folder of every
/// rename / move / promote / demote / merge / split.  Anything under one of
/// these roots may legitimately be absent from the workspace at merge time.
fn removal_roots(ops: &[Op], synthetic_dir: &str) -> Vec<PathBuf> {
    let prefix = format!("{}/", synthetic_dir.trim_end_matches('/'));
    let rel = |p: &str| -> PathBuf {
        let p = p.trim_start_matches("./");
        PathBuf::from(
            p.strip_prefix(prefix.as_str())
                .unwrap_or(p)
                .trim_end_matches('/'),
        )
    };
    let mut roots = Vec::new();
    for op in ops {
        match op {
            Op::RenameTopic(o) => roots.push(rel(&o.from)),
            Op::RenameAtomic(o) => roots.push(rel(&o.path)),
            Op::MoveAtomic(o) => roots.push(rel(&o.from_path)),
            Op::PromoteAtomic(o) => roots.push(rel(&o.from_path)),
            Op::DemoteTopic(o) => roots.push(rel(&o.from_topic)),
            Op::MergeTopics(o) => roots.extend(o.from.iter().map(|t| rel(t))),
            Op::SplitTopic(o) => roots.push(rel(&o.from)),
            Op::CreateNote(_) | Op::UpdateNote(_) | Op::SetEmbed(_) => {}
        }
    }
    roots.retain(|r| !r.as_os_str().is_empty());
    roots
}

/// What merge-back will do to vault paths that are absent from the workspace.
#[derive(Debug, Default)]
pub struct RemovalPlan {
    /// Files removed because a structural op moved/renamed them away.
    pub delete: Vec<PathBuf>,
    /// Files absent from the workspace but modified in the vault after the
    /// session started (the user edited/created them in the vault while the
    /// session was open).  Kept as-is.
    pub keep_newer: Vec<PathBuf>,
}

/// Decide what to do with every vault `_synthetic/` file that is missing
/// from the workspace, and refuse outright if the workspace looks damaged.
///
/// The AI is forbidden from deleting or moving notes itself (the guard hook
/// blocks `rm`/`mv`); the only legitimate way for a note to disappear is a
/// structural op.  So a vault note that is missing from the workspace, isn't
/// covered by an op, and predates the session means the workspace lost files
/// behind our back (temp-dir sweep, manual deletion, crashed copy).  Merging
/// in that state would delete the user's notes, so this returns an error and
/// nothing in the vault is touched.
pub fn plan_removals(
    workspace_root: &Path,
    vault_root: &Path,
    synthetic_dir: &str,
    ops: &[Op],
    session_started: Option<std::time::SystemTime>,
) -> Result<RemovalPlan> {
    let ws_synthetic = workspace_root.join(synthetic_dir);
    let vault_synthetic = vault_root.join(synthetic_dir);

    if !ws_synthetic.is_dir() {
        bail!(
            "workspace is missing its {}/ folder ({}). It was probably deleted while the \
             session was open (e.g. a temp-directory cleanup). Refusing to merge — the vault \
             has NOT been modified.",
            synthetic_dir,
            ws_synthetic.display()
        );
    }
    if !vault_synthetic.is_dir() {
        return Ok(RemovalPlan::default());
    }

    let roots = removal_roots(ops, synthetic_dir);
    let mut plan = RemovalPlan::default();
    let mut unexplained: Vec<PathBuf> = Vec::new();

    for entry in walkdir::WalkDir::new(&vault_synthetic) {
        let entry = entry
            .with_context(|| format!("scanning {} before merge-back", vault_synthetic.display()))?;
        if entry.file_type().is_dir() {
            continue;
        }
        let rel = match entry.path().strip_prefix(&vault_synthetic) {
            Ok(r) => r.to_path_buf(),
            Err(_) => continue,
        };
        if ws_synthetic.join(&rel).exists() {
            continue;
        }
        if roots.iter().any(|root| rel.starts_with(root)) {
            plan.delete.push(rel);
            continue;
        }
        let modified_during_session = match (session_started, entry.metadata().ok()) {
            (Some(start), Some(md)) => md.modified().map(|m| m > start).unwrap_or(false),
            _ => false,
        };
        if modified_during_session {
            plan.keep_newer.push(rel);
        } else {
            unexplained.push(rel);
        }
    }

    if !unexplained.is_empty() {
        unexplained.sort();
        let shown: Vec<String> = unexplained
            .iter()
            .take(15)
            .map(|p| format!("  {}/{}", synthetic_dir, p.display()))
            .collect();
        let more = if unexplained.len() > shown.len() {
            format!("\n  … and {} more", unexplained.len() - shown.len())
        } else {
            String::new()
        };
        bail!(
            "{} note(s) in the vault are missing from the workspace and no rename/move/merge \
             op accounts for them:\n{}{}\n\nThe workspace ({}) was probably damaged while \
             the session was open (e.g. a temp-directory cleanup). Refusing to merge — the \
             vault has NOT been modified. Restore the missing files into the workspace, or \
             discard the session with `csnotes recover --discard`.",
            unexplained.len(),
            shown.join("\n"),
            more,
            workspace_root.display()
        );
    }

    plan.delete.sort();
    plan.keep_newer.sort();
    Ok(plan)
}

/// Merge the workspace's `_synthetic/` into the vault, then clean up.
/// Called only after the invariant suite passes.
///
/// `ops` is the session's full operation list (used to authorise removals);
/// `session_started` is when the session began (vault files modified after
/// that and absent from the workspace are kept, not deleted).  See
/// [`plan_removals`] — it runs before anything in the vault is written.
pub fn merge_back(
    workspace_root: &Path,
    vault_root: &Path,
    synthetic_dir: &str,
    ops: &[Op],
    session_started: Option<std::time::SystemTime>,
) -> Result<()> {
    let ws_synthetic = workspace_root.join(synthetic_dir);
    let vault_synthetic = vault_root.join(synthetic_dir);

    // Decide removals FIRST; bails before any vault write if the workspace
    // looks damaged.
    let plan = plan_removals(
        workspace_root,
        vault_root,
        synthetic_dir,
        ops,
        session_started,
    )?;

    // Ensure vault synthetic dir exists
    fs::create_dir_all(&vault_synthetic)?;

    // Copy each file from the workspace into the vault.
    for entry in walkdir::WalkDir::new(&ws_synthetic) {
        let entry =
            entry.with_context(|| format!("reading workspace {}", ws_synthetic.display()))?;
        let rel = entry.path().strip_prefix(&ws_synthetic).unwrap();
        let dest = vault_synthetic.join(rel);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&dest)?;
        } else {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(entry.path(), &dest)?;
        }
    }

    // Remove vault files that structural ops (rename_topic, rename_atomic, …)
    // moved away — without this pass the old file would linger next to the
    // renamed one.  Only paths authorised by `plan_removals` are touched.
    for rel in &plan.delete {
        fs::remove_file(vault_synthetic.join(rel)).ok();
    }
    for rel in &plan.keep_newer {
        eprintln!(
            "warning: kept {}/{} — it changed in the vault during the session and is not in the workspace",
            synthetic_dir,
            rel.display()
        );
    }

    // Prune directories left empty (deepest first).  Never recursive: a
    // directory that still holds anything is left alone.
    let mut dirs: Vec<PathBuf> = walkdir::WalkDir::new(&vault_synthetic)
        .min_depth(1)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_dir())
        .filter(|e| {
            e.path()
                .strip_prefix(&vault_synthetic)
                .map(|rel| !ws_synthetic.join(rel).is_dir())
                .unwrap_or(false)
        })
        .map(|e| e.path().to_path_buf())
        .collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for d in &dirs {
        let _ = fs::remove_dir(d); // fails (harmlessly) if not empty
    }

    // After all files are in place, rebuild the `cross_embedded_in` reverse
    // index so every atomic note knows which index notes embed it.
    rebuild_cross_embedded_in(&vault_synthetic)?;

    // Copy any journal entries the AI wrote during this session.  Journal
    // files are append-only — we never delete vault entries that are absent
    // from the workspace (old entries from prior sessions must be preserved).
    let ws_journal = workspace_root.join("_journal");
    if ws_journal.exists() {
        let vault_journal = vault_root.join("_journal");
        for entry in walkdir::WalkDir::new(&ws_journal)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let rel = entry.path().strip_prefix(&ws_journal).unwrap();
            let dest = vault_journal.join(rel);
            if entry.file_type().is_dir() {
                fs::create_dir_all(&dest)?;
            } else {
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(entry.path(), &dest)?;
            }
        }
    }

    Ok(())
}

/// Rebuild the `cross_embedded_in` frontmatter field for every atomic note in
/// `synthetic_root`.
///
/// Scans all `.md` files for `![[stem#^block-id]]` embed links, builds a
/// reverse map `atomic_stem → [index_stems_that_embed_it]`, then updates only
/// the notes whose stored value differs from the computed one.
pub fn rebuild_cross_embedded_in(synthetic_root: &Path) -> Result<()> {
    use std::collections::HashMap;

    // Phase 1: forward scan — which index notes embed which atomics?
    let mut embedded_by: HashMap<String, Vec<String>> = HashMap::new();

    for entry in walkdir::WalkDir::new(synthetic_root)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "md"))
    {
        let content = match crate::frontmatter::read_note(entry.path()) {
            Ok(c) => c,
            Err(_) => continue,
        };

        let embeds = crate::obsidian::extract_embeds(&content);
        if embeds.is_empty() {
            continue;
        }

        let index_stem = match entry.path().file_stem().and_then(|s| s.to_str()) {
            Some(s) => s.to_string(),
            None => continue,
        };

        for embed in embeds {
            if embed.is_block_anchor() {
                // Normalize to lowercase so case-insensitive Obsidian links
                // (e.g. ![[Sorting]] → sorting.md) are matched correctly.
                embedded_by
                    .entry(embed.file.to_lowercase())
                    .or_default()
                    .push(index_stem.clone());
            }
        }
    }

    // Deduplicate and sort for stable output.
    for list in embedded_by.values_mut() {
        list.sort();
        list.dedup();
    }

    // Phase 2: update atomic notes whose stored value differs.
    for entry in walkdir::WalkDir::new(synthetic_root)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "md"))
    {
        let stem = match entry.path().file_stem().and_then(|s| s.to_str()) {
            Some(s) => s.to_string(),
            None => continue,
        };

        let content = match crate::frontmatter::read_note(entry.path()) {
            Ok(c) => c,
            Err(_) => continue,
        };

        let (yaml, body) = match crate::frontmatter::split_frontmatter(&content) {
            Some(pair) => pair,
            None => continue,
        };

        let mut fm: crate::frontmatter::NoteFrontmatter = match serde_yml::from_str(yaml) {
            Ok(fm) => fm,
            Err(_) => continue,
        };

        // Only atomic notes carry cross_embedded_in.
        if fm.block_id.is_none() {
            continue;
        }

        let new_value: Option<Vec<String>> = {
            let v = embedded_by
                .get(&stem.to_lowercase())
                .cloned()
                .unwrap_or_default();
            if v.is_empty() {
                None
            } else {
                Some(v)
            }
        };

        // Only write when the value actually changes to avoid unnecessary
        // file rewrites.
        let unchanged = match (&fm.cross_embedded_in, &new_value) {
            (None, None) => true,
            (Some(a), Some(b)) => a == b,
            _ => false,
        };

        if !unchanged {
            fm.cross_embedded_in = new_value;
            crate::frontmatter::write_frontmatter(entry.path(), &fm, body)?;
        }
    }

    Ok(())
}

/// Take a snapshot of the workspace's own `_synthetic/` copy before running
/// commit ops, so the workspace can be restored to a clean state if any op
/// fails (letting the user fix the issue and retry `csnotes commit`).
pub fn take_workspace_snapshot(workspace_root: &Path, synthetic_dir: &str) -> Result<PathBuf> {
    let src = workspace_root.join(synthetic_dir);
    let snapshot = workspace_root.join("_synthetic_pre_commit");
    if src.exists() {
        copy_dir(&src, &snapshot)?;
    } else {
        fs::create_dir_all(&snapshot)?;
    }
    Ok(snapshot)
}

/// Restore the workspace's `_synthetic/` from the pre-commit snapshot taken by
/// `take_workspace_snapshot`, then remove the snapshot directory.
pub fn restore_workspace_snapshot(workspace_root: &Path, synthetic_dir: &str) -> Result<()> {
    let snapshot = workspace_root.join("_synthetic_pre_commit");
    if !snapshot.exists() {
        return Ok(());
    }
    let current = workspace_root.join(synthetic_dir);
    if current.exists() {
        fs::remove_dir_all(&current)?;
    }
    fs::rename(&snapshot, &current)?;
    Ok(())
}

/// Remove the workspace pre-commit snapshot after a successful commit.
pub fn cleanup_workspace_snapshot(workspace_root: &Path) -> Result<()> {
    let snapshot = workspace_root.join("_synthetic_pre_commit");
    if snapshot.exists() {
        fs::remove_dir_all(&snapshot).ok();
    }
    Ok(())
}

/// Restore a pre-merge snapshot (called by `recover` if a crash interrupted
/// the merge).
pub fn restore_snapshot(vault_root: &Path, synthetic_dir: &str, run_id: &str) -> Result<()> {
    let snapshot = vault_root.join(format!("_synthetic_snapshot_{}", run_id));
    if !snapshot.exists() {
        return Ok(()); // nothing to restore
    }

    let current = vault_root.join(synthetic_dir);
    let broken = vault_root.join(format!("_synthetic_broken_{}", run_id));

    // Move current → broken (in case we need to inspect it)
    if current.exists() {
        fs::rename(&current, &broken)?;
    }

    // Move snapshot → current
    fs::rename(&snapshot, &current)?;

    // Clean up broken dir
    if broken.exists() {
        fs::remove_dir_all(&broken).ok();
    }

    Ok(())
}

/// Delete workspace and snapshot directories after a successful merge.
pub fn cleanup(workspace_root: &Path, vault_root: &Path, run_id: &str) -> Result<()> {
    let snapshot = vault_root.join(format!("_synthetic_snapshot_{}", run_id));
    if workspace_root.exists() {
        fs::remove_dir_all(workspace_root).ok();
    }
    if snapshot.exists() {
        fs::remove_dir_all(snapshot).ok();
    }
    Ok(())
}

// ── Utilities ─────────────────────────────────────────────────────────────────

pub(crate) fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    for entry in walkdir::WalkDir::new(src)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        let rel = entry.path().strip_prefix(src).unwrap();
        let dest = dst.join(rel);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&dest)?;
        } else {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(entry.path(), &dest)?;
        }
    }
    Ok(())
}

fn make_readonly(path: &Path) -> Result<()> {
    let mut perms = fs::metadata(path)?.permissions();
    perms.set_readonly(true);
    fs::set_permissions(path, perms)?;
    Ok(())
}

fn sanitise(path: &str) -> String {
    path.replace(['/', '\\', '.', ' '], "_")
}

/// Lead line for a scanned source PDF, so the model knows the page markers
/// below are the document itself, not figures in a text document.
fn scanned_source_note(source_id: &str, rendered: bool) -> String {
    if rendered {
        "_Scanned document (handwriting or photographed pages, no extractable \
         text) — the page images below are the content; read them._"
            .to_string()
    } else {
        format!(
            "_Scanned document (handwriting or photographed pages, no extractable \
             text). Page images are only included when it is processed on its \
             own: `csnotes process --source {}`._",
            source_id
        )
    }
}

/// Which slides of an extracted PDF/PPTX get images in the workspace.
#[derive(Clone, Copy)]
enum SlideImages<'a> {
    /// Text and visual markers only.
    Off,
    /// Lecture decks: every visual slide gets an image.
    Visual {
        workspace_root: &'a Path,
        stem: &'a str,
        max_images: usize,
    },
    /// Sources: a textbook's blank and figure pages would exhaust the image
    /// cap meant for lecture slides, so pages are rendered only when the
    /// whole PDF is a scan (handwriting, photographed paper) and the images
    /// are the only content there is.
    ScansOnly {
        workspace_root: &'a Path,
        stem: &'a str,
        max_images: usize,
    },
}

/// Output of `extract_slides_to_markdown`.
struct ExtractedSlides {
    markdown: String,
    /// The file is a PDF with (almost) no extractable text — see
    /// `crate::slides::looks_scanned`.
    scanned: bool,
}

/// Run the full slide extraction pipeline for a PDF or PPTX file and return
/// the rendered Markdown.  `ext` must be `"pdf"` or `"pptx"`.
///
/// Images, when `images` asks for them, are written to
/// `<workspace_root>/_images/<stem>-…`, within whatever remains of the
/// workspace's image cap (`max_images`).
fn extract_slides_to_markdown(
    path: &Path,
    ext: &str,
    images: SlideImages<'_>,
) -> std::result::Result<ExtractedSlides, crate::slides::SlideError> {
    let raw = if ext == "pdf" {
        crate::slides::extract_pdf(path)?
    } else {
        crate::slides::extract_pptx(path)?
    };
    let scanned = ext == "pdf" && crate::slides::looks_scanned(&raw);
    let mut processed = crate::slides::process(raw);
    let target = match images {
        SlideImages::Off => None,
        SlideImages::Visual {
            workspace_root,
            stem,
            max_images,
        } => Some((workspace_root, stem, max_images)),
        SlideImages::ScansOnly {
            workspace_root,
            stem,
            max_images,
        } => scanned.then_some((workspace_root, stem, max_images)),
    };
    if let Some((workspace_root, stem, max_images)) = target {
        let mut budget = remaining_image_budget(workspace_root, max_images);
        if ext == "pdf" {
            crate::slides::render_pdf_visuals(
                path,
                &mut processed,
                workspace_root,
                stem,
                &mut budget,
            );
        } else {
            crate::slides::extract_pptx_visuals(
                path,
                &mut processed,
                workspace_root,
                stem,
                &mut budget,
            );
        }
        make_images_readonly(workspace_root)?;
    }
    Ok(ExtractedSlides {
        markdown: crate::slides::to_workspace_markdown(&processed),
        scanned,
    })
}

/// How many more images this workspace may take before hitting `max_images`.
fn remaining_image_budget(workspace_root: &Path, max_images: usize) -> usize {
    max_images.saturating_sub(count_workspace_images(workspace_root))
}

fn count_workspace_images(workspace_root: &Path) -> usize {
    fs::read_dir(workspace_root.join(crate::slides::IMAGES_DIR))
        .map(|rd| rd.filter_map(|e| e.ok()).count())
        .unwrap_or(0)
}

fn make_images_readonly(
    workspace_root: &Path,
) -> std::result::Result<(), crate::slides::SlideError> {
    let Ok(rd) = fs::read_dir(workspace_root.join(crate::slides::IMAGES_DIR)) else {
        return Ok(());
    };
    for entry in rd.filter_map(|e| e.ok()) {
        make_readonly(&entry.path())
            .map_err(|e| crate::slides::SlideError(format!("cannot protect slide image: {e}")))?;
    }
    Ok(())
}

/// If `src` is named like a document (`.pdf`, `.pptx`, `.docx`) but holds a
/// viewable image, warn and return the image's real extension.  `handling`
/// finishes the warning with what happens to the file.
fn misnamed_image(src: &Path, ext: &str, label: &str, handling: &str) -> Option<&'static str> {
    if !crate::slides::SNIFFED_DOCUMENT_EXTENSIONS.contains(&ext) {
        return None;
    }
    let real = crate::slides::sniff_image_ext(src)?;
    crate::ui::warn_line(format!(
        "warning: '{label}' is named .{ext} but is a {} image — {handling}; rename it to \
         .{real} (an image holds one page: re-export it if it should have more)",
        real.to_ascii_uppercase()
    ));
    Some(real)
}

/// Copy an image artifact into `_images/` and write a small `input_*.md`
/// pointing at it, so the model sees it alongside the other inputs.  Skips
/// with a warning once the workspace image cap is reached.
fn copy_image_artifact(
    src: &Path,
    rel_path: &str,
    ext: &str,
    course: &str,
    date: &str,
    workspace_root: &Path,
    max_images: usize,
) -> Result<()> {
    if remaining_image_budget(workspace_root, max_images) == 0 {
        crate::ui::warn_line(format!(
            "warning: image cap ({max_images}) reached — skipping image artifact '{rel_path}' \
             (raise it with `csnotes process --max-images <N>`)"
        ));
        return Ok(());
    }
    let images_dir = workspace_root.join(crate::slides::IMAGES_DIR);
    fs::create_dir_all(&images_dir)?;
    let name = format!("{}.{}", sanitise(rel_path), ext);
    let dest = images_dir.join(&name);
    fs::copy(src, &dest)?;
    make_readonly(&dest)?;

    let file_name = Path::new(rel_path)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let body = format!(
        "Image artifact `{}` — view `{}/{}`.\n",
        file_name,
        crate::slides::IMAGES_DIR,
        name
    );
    let wrapped = xml_wrap(
        &body,
        "artifact_image",
        &[("file", &file_name), ("course", course), ("date", date)],
    );
    let input = workspace_root.join(format!("input_{}.md", sanitise(rel_path)));
    fs::write(&input, wrapped)?;
    make_readonly(&input)?;
    Ok(())
}

/// Returns true for file extensions that are safe to read as UTF-8 text and
/// pass to the AI.  Binary formats (PDF, PPTX, images, …) return false and
/// are silently skipped during workspace assembly.
fn is_text_artifact_ext(ext: &str) -> bool {
    matches!(
        ext,
        "md" | "txt"
            | "html"
            | "htm"
            | "tex"
            | "py"
            | "java"
            | "rs"
            | "js"
            | "ts"
            | "jsx"
            | "tsx"
            | "c"
            | "cpp"
            | "h"
            | "hpp"
            | "cc"
            | "cxx"
            | "go"
            | "rb"
            | "swift"
            | "kt"
            | "kts"
            | "cs"
            | "fs"
            | "ml"
            | "mli"
            | "hs"
            | "lhs"
            | "r"
            | "rmd"
            | "sql"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "yaml"
            | "yml"
            | "toml"
            | "json"
            | "xml"
            | "csv"
            | "ipynb"
    )
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const MAX_IMAGES: usize = crate::slides::MAX_IMAGES_PER_WORKSPACE;

    fn write_file(root: &std::path::Path, rel: &str, content: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn atomic_note(topic: &str, slug: &str) -> String {
        format!(
            "---\ncsnotes_schema: 1\nkind: atomic\ntopic: {topic}\ntitle: {slug}\n\
             block_id: {slug}\ncontributing_sessions: []\ncontributing_sources: []\n\
             created: \"2026-01-01T00:00:00Z\"\nlast_updated: \"2026-01-01T00:00:00Z\"\n---\n\
             \nBody text.\n\n^{slug}\n"
        )
    }

    fn index_note_with_embeds(topic: &str, embeds: &[&str]) -> String {
        let embed_lines: String = embeds
            .iter()
            .map(|s| format!("![[{}#^{}]]\n", s, s))
            .collect();
        format!(
            "---\ncsnotes_schema: 1\nkind: index\ntopic: {topic}\ntitle: {topic}\n\
             embeds: [{}]\ncontributing_sessions: []\ncontributing_sources: []\n\
             created: \"2026-01-01T00:00:00Z\"\nlast_updated: \"2026-01-01T00:00:00Z\"\n---\n\
             \n{embed_lines}",
            embeds
                .iter()
                .map(|s| format!("\"{}\"", s))
                .collect::<Vec<_>>()
                .join(", "),
            embed_lines = embed_lines,
        )
    }

    /// Basic rebuild: one index embeds two atomics.
    #[test]
    fn rebuild_cross_embedded_in_sets_embedders() {
        let tmp = TempDir::new().unwrap();
        let syn = tmp.path();

        write_file(syn, "cs/sorting.md", &atomic_note("cs", "sorting"));
        write_file(syn, "cs/searching.md", &atomic_note("cs", "searching"));
        write_file(
            syn,
            "cs/cs.md",
            &index_note_with_embeds("cs", &["sorting", "searching"]),
        );

        rebuild_cross_embedded_in(syn).unwrap();

        let sorting = std::fs::read_to_string(syn.join("cs/sorting.md")).unwrap();
        assert!(
            sorting.contains("cross_embedded_in:"),
            "cross_embedded_in should be set on sorting"
        );
        assert!(sorting.contains("cs"), "sorting should list cs as embedder");

        let searching = std::fs::read_to_string(syn.join("cs/searching.md")).unwrap();
        assert!(searching.contains("cross_embedded_in:"));
        assert!(searching.contains("cs"));
    }

    /// Atomic not embedded anywhere should have cross_embedded_in: null / absent.
    #[test]
    fn rebuild_clears_cross_embedded_in_when_no_embedders() {
        let tmp = TempDir::new().unwrap();
        let syn = tmp.path();

        // Atomic with a stale cross_embedded_in value (e.g. from a previous session)
        write_file(
            syn,
            "cs/orphan.md",
            "---\ncsnotes_schema: 1\nkind: atomic\ntopic: cs\ntitle: orphan\n\
             block_id: orphan\ncontributing_sessions: []\ncontributing_sources: []\n\
             cross_embedded_in:\n  - old-index\n\
             created: \"2026-01-01T00:00:00Z\"\nlast_updated: \"2026-01-01T00:00:00Z\"\n---\n\
             \nBody.\n\n^orphan\n",
        );
        // No index note that embeds it
        write_file(syn, "cs/cs.md", &index_note_with_embeds("cs", &[]));

        rebuild_cross_embedded_in(syn).unwrap();

        let orphan = std::fs::read_to_string(syn.join("cs/orphan.md")).unwrap();
        // After rebuild, stale value should be cleared (None → not serialised)
        assert!(
            !orphan.contains("old-index"),
            "stale embedder should have been removed"
        );
    }

    /// Rebuild is idempotent: running it twice gives the same result.
    #[test]
    fn rebuild_cross_embedded_in_is_idempotent() {
        let tmp = TempDir::new().unwrap();
        let syn = tmp.path();

        write_file(syn, "cs/sorting.md", &atomic_note("cs", "sorting"));
        write_file(syn, "cs/cs.md", &index_note_with_embeds("cs", &["sorting"]));

        rebuild_cross_embedded_in(syn).unwrap();
        let after_first = std::fs::read_to_string(syn.join("cs/sorting.md")).unwrap();

        rebuild_cross_embedded_in(syn).unwrap();
        let after_second = std::fs::read_to_string(syn.join("cs/sorting.md")).unwrap();

        assert_eq!(after_first, after_second, "rebuild should be idempotent");
    }

    /// Cross-topic embed: index in topic A embeds atomic from topic B.
    #[test]
    fn rebuild_handles_cross_topic_embeds() {
        let tmp = TempDir::new().unwrap();
        let syn = tmp.path();

        write_file(
            syn,
            "algorithms/sorting.md",
            &atomic_note("algorithms", "sorting"),
        );
        // Index in a different topic embeds the atomic
        write_file(
            syn,
            "overview/overview.md",
            &index_note_with_embeds("overview", &["sorting"]),
        );

        rebuild_cross_embedded_in(syn).unwrap();

        let sorting = std::fs::read_to_string(syn.join("algorithms/sorting.md")).unwrap();
        assert!(sorting.contains("cross_embedded_in:"));
        assert!(sorting.contains("overview"));
    }

    // ── Source workspace helpers ───────────────────────────────────────────────

    use crate::config::{AiBackend, SkillVariant, SnapshotMode};
    use crate::manifest::{
        ArtifactEntry, ArtifactKind, ManifestConfig, RecordingExport, RecordingKind, SessionEntry,
        SessionStatus, SourceEntry, SourceKind, SourceStatus,
    };

    fn make_source_entry(kind: SourceKind, courses: Vec<String>) -> SourceEntry {
        SourceEntry {
            path: String::new(),
            kind,
            status: SourceStatus::Unprocessed,
            last_processed_at: None,
            heading_scheme: vec![],
            topics_updated: vec![],
            summary: None,
            tags: vec![],
            courses,
        }
    }

    fn make_manifest_for_sources() -> Manifest {
        Manifest::empty(
            std::path::PathBuf::from("/tmp"),
            ManifestConfig {
                raw_dir: "notes".into(),
                recordings_dir: "recordings".into(),
                artifacts_dir: "artifacts".into(),
                sources_dir: "sources".into(),
                synthetic_dir: "_synthetic".into(),
                generated_dir: "_generated".into(),
                filename_format: "{course}-{mm}-{dd}".into(),
                default_backend: AiBackend::Mock,
                skill_variant: SkillVariant::Claude,
                snapshot_mode: SnapshotMode::PreMerge,
            },
        )
    }

    #[test]
    fn source_visible_untagged_textbook_included_for_any_course() {
        let entry = make_source_entry(SourceKind::Textbook, vec![]);
        assert!(source_visible_for_course(&entry, "CPSC5001"));
        assert!(source_visible_for_course(&entry, "CPSC5002"));
        assert!(source_visible_for_course(&entry, ""));
    }

    #[test]
    fn source_visible_tagged_textbook_filtered_by_course() {
        let entry = make_source_entry(SourceKind::Textbook, vec!["CPSC5001".into()]);
        assert!(source_visible_for_course(&entry, "CPSC5001"));
        assert!(!source_visible_for_course(&entry, "CPSC5002"));
    }

    #[test]
    fn source_visible_textbook_tagged_multiple_courses() {
        let entry = make_source_entry(
            SourceKind::Textbook,
            vec!["CPSC5001".into(), "CPSC5002".into()],
        );
        assert!(source_visible_for_course(&entry, "CPSC5001"));
        assert!(source_visible_for_course(&entry, "CPSC5002"));
        assert!(!source_visible_for_course(&entry, "CPSC5003"));
    }

    #[test]
    fn source_visible_course_tags_apply_to_every_kind() {
        for kind in [
            SourceKind::AiConversation,
            SourceKind::Paper,
            SourceKind::Other,
            SourceKind::PersonalNotes,
            SourceKind::AssignmentFeedback,
        ] {
            let tagged = make_source_entry(kind, vec!["CPSC5001".into()]);
            assert!(
                source_visible_for_course(&tagged, "CPSC5001"),
                "{}",
                kind.as_str()
            );
            assert!(
                !source_visible_for_course(&tagged, "CPSC5005"),
                "{} tagged CPSC5001 must not leak into CPSC5005",
                kind.as_str()
            );
            let untagged = make_source_entry(kind, vec![]);
            assert!(
                source_visible_for_course(&untagged, "CPSC5005"),
                "{}",
                kind.as_str()
            );
        }
    }

    #[test]
    fn source_visible_course_mediated_kinds() {
        for kind in [SourceKind::Syllabus, SourceKind::WorkedExample] {
            let untagged = make_source_entry(kind, vec![]);
            assert!(
                source_visible_for_course(&untagged, "CPSC5001"),
                "{} untagged should be visible everywhere",
                kind.as_str()
            );

            let tagged = make_source_entry(kind, vec!["CPSC5001".into()]);
            assert!(
                source_visible_for_course(&tagged, "CPSC5001"),
                "{} tagged CPSC5001 should be visible for CPSC5001",
                kind.as_str()
            );
            assert!(
                !source_visible_for_course(&tagged, "CPSC5002"),
                "{} tagged CPSC5001 should not be visible for CPSC5002",
                kind.as_str()
            );
        }
    }

    fn manifest_with_old_and_new_course_sources() -> Manifest {
        use crate::manifest::{SessionEntry, SessionStatus};
        let mut manifest = make_manifest_for_sources();
        manifest.sessions.insert(
            "CPSC5002-08-19".into(),
            SessionEntry {
                course: "CPSC5002".into(),
                date: chrono::NaiveDate::from_ymd_opt(2026, 8, 19).unwrap(),
                raw_note: "notes/CPSC5002-08-19.md".into(),
                recording_exports: vec![],
                artifacts: vec![],
                status: SessionStatus::Unprocessed,
                recording_missing: false,
                filename_format: "{course}-{mm}-{dd}".into(),
                processed_at: None,
                started_at: None,
                topics_updated: vec![],
            },
        );
        manifest.sources.insert(
            "AI/Java-boxing".into(),
            make_source_entry(SourceKind::AiConversation, vec!["CPSC5002".into()]),
        );
        manifest.sources.insert(
            "AI/Cpp-scope".into(),
            make_source_entry(SourceKind::AiConversation, vec!["CPSC5005".into()]),
        );
        manifest.sources.insert(
            "Other/BigO".into(),
            make_source_entry(SourceKind::Other, vec![]),
        );
        manifest
    }

    #[test]
    fn is_dormant_rules() {
        let active = vec!["CPSC5005".to_string()];
        let old = make_source_entry(
            SourceKind::Textbook,
            vec!["CPSC5001".into(), "CPSC5002".into()],
        );
        let mixed = make_source_entry(
            SourceKind::Textbook,
            vec!["CPSC5002".into(), "CPSC5005".into()],
        );
        let untagged = make_source_entry(SourceKind::Textbook, vec![]);
        assert!(old.is_dormant(&active));
        assert!(
            !mixed.is_dormant(&active),
            "one active course keeps it awake"
        );
        assert!(!untagged.is_dormant(&active));
        assert!(
            !old.is_dormant(&[]),
            "flat vaults (no active_courses) have no dormancy"
        );
    }

    #[test]
    fn sources_for_scope_topic_excludes_dormant() {
        let manifest = manifest_with_old_and_new_course_sources();
        let active = vec!["CPSC5005".to_string()];
        let scope = WorkspaceScope::Topic {
            topic: "java".into(),
        };
        let mut ids = sources_for_scope(&manifest, &scope, &active);
        ids.sort();
        assert_eq!(ids, vec!["AI/Cpp-scope", "Other/BigO"]);

        // Re-activating the course brings its sources back.
        let active = vec!["CPSC5005".to_string(), "CPSC5002".to_string()];
        assert_eq!(sources_for_scope(&manifest, &scope, &active).len(), 3);
    }

    #[test]
    fn sources_for_scope_old_course_session_still_sees_its_sources() {
        // Processing a leftover CPSC5002 session after the course was retired
        // must still include CPSC5002-tagged sources (dormancy is only for
        // course-less scopes), and must not include CPSC5005's.
        let manifest = manifest_with_old_and_new_course_sources();
        let scope = WorkspaceScope::Session {
            session_id: "CPSC5002-08-19".into(),
        };
        let mut ids = sources_for_scope(&manifest, &scope, &["CPSC5005".to_string()]);
        ids.sort();
        assert_eq!(ids, vec!["AI/Java-boxing", "Other/BigO"]);
    }

    #[test]
    fn sources_for_scope_explicit_source_includes_dormant() {
        let manifest = manifest_with_old_and_new_course_sources();
        let scope = WorkspaceScope::Source {
            source_ids: vec!["AI/Java-boxing".into()],
        };
        assert_eq!(
            sources_for_scope(&manifest, &scope, &["CPSC5005".to_string()]),
            vec!["AI/Java-boxing"]
        );
    }

    #[test]
    fn sources_for_scope_session_excludes_other_course_textbook() {
        let mut manifest = make_manifest_for_sources();
        // Session for CPSC5001
        use crate::manifest::{SessionEntry, SessionStatus};
        manifest.sessions.insert(
            "CPSC5001-01-01".into(),
            SessionEntry {
                course: "CPSC5001".into(),
                date: chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                raw_note: "notes/CPSC5001-01-01.md".into(),
                recording_exports: vec![],
                artifacts: vec![],
                status: SessionStatus::Unprocessed,
                recording_missing: false,
                filename_format: "{course}-{mm}-{dd}".into(),
                processed_at: None,
                started_at: None,
                topics_updated: vec![],
            },
        );
        manifest.sources.insert(
            "Textbooks/SICP/Ch01".into(),
            make_source_entry(SourceKind::Textbook, vec!["CPSC5001".into()]),
        );
        manifest.sources.insert(
            "Textbooks/TAPL/Ch01".into(),
            make_source_entry(SourceKind::Textbook, vec!["CPSC5002".into()]),
        );
        manifest.sources.insert(
            "AI-Conversations/Gemini/sorting".into(),
            make_source_entry(SourceKind::AiConversation, vec![]),
        );

        let scope = WorkspaceScope::Session {
            session_id: "CPSC5001-01-01".into(),
        };
        let ids = sources_for_scope(&manifest, &scope, &[]);

        assert!(
            ids.contains(&"Textbooks/SICP/Ch01"),
            "SICP (CPSC5001) should be included"
        );
        assert!(
            !ids.contains(&"Textbooks/TAPL/Ch01"),
            "TAPL (CPSC5002) should be excluded"
        );
        assert!(
            ids.contains(&"AI-Conversations/Gemini/sorting"),
            "AI conversation always included"
        );
    }

    #[test]
    fn sources_for_scope_source_returns_only_listed_ids() {
        let mut manifest = make_manifest_for_sources();
        manifest.sources.insert(
            "Textbooks/SICP/Ch01".into(),
            make_source_entry(SourceKind::Textbook, vec![]),
        );
        manifest.sources.insert(
            "Textbooks/SICP/Ch02".into(),
            make_source_entry(SourceKind::Textbook, vec![]),
        );
        manifest.sources.insert(
            "Textbooks/TAPL/Ch01".into(),
            make_source_entry(SourceKind::Textbook, vec![]),
        );

        let scope = WorkspaceScope::Source {
            source_ids: vec!["Textbooks/SICP/Ch01".into(), "Textbooks/SICP/Ch02".into()],
        };
        let ids = sources_for_scope(&manifest, &scope, &[]);
        assert_eq!(ids, vec!["Textbooks/SICP/Ch01", "Textbooks/SICP/Ch02"]);
    }

    #[test]
    fn staged_source_excluded_from_session_scope() {
        let mut manifest = make_manifest_for_sources();
        use crate::manifest::{SessionEntry, SessionStatus};
        manifest.sessions.insert(
            "CPSC5001-01-01".into(),
            SessionEntry {
                course: "CPSC5001".into(),
                date: chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                raw_note: "notes/CPSC5001-01-01.md".into(),
                recording_exports: vec![],
                artifacts: vec![],
                status: SessionStatus::Unprocessed,
                recording_missing: false,
                filename_format: "{course}-{mm}-{dd}".into(),
                processed_at: None,
                started_at: None,
                topics_updated: vec![],
            },
        );
        let mut staged = make_source_entry(SourceKind::Textbook, vec![]);
        staged.status = SourceStatus::Staged;
        manifest
            .sources
            .insert("Textbooks/Zybooks/Ch07".into(), staged);
        manifest.sources.insert(
            "Textbooks/Zybooks/Ch01".into(),
            make_source_entry(SourceKind::Textbook, vec![]),
        );

        let scope = WorkspaceScope::Session {
            session_id: "CPSC5001-01-01".into(),
        };
        let ids = sources_for_scope(&manifest, &scope, &[]);
        assert!(
            !ids.contains(&"Textbooks/Zybooks/Ch07"),
            "staged source must be excluded"
        );
        assert!(
            ids.contains(&"Textbooks/Zybooks/Ch01"),
            "unprocessed source must be included"
        );
    }

    #[test]
    fn staged_source_excluded_from_topic_scope() {
        let mut manifest = make_manifest_for_sources();
        let mut staged = make_source_entry(SourceKind::Textbook, vec![]);
        staged.status = SourceStatus::Staged;
        manifest
            .sources
            .insert("Textbooks/Zybooks/Ch07".into(), staged);
        manifest.sources.insert(
            "Textbooks/Zybooks/Ch01".into(),
            make_source_entry(SourceKind::Textbook, vec![]),
        );

        let scope = WorkspaceScope::Topic {
            topic: "algorithms".into(),
        };
        let ids = sources_for_scope(&manifest, &scope, &[]);
        assert!(
            !ids.contains(&"Textbooks/Zybooks/Ch07"),
            "staged source must be excluded"
        );
        assert!(ids.contains(&"Textbooks/Zybooks/Ch01"));
    }

    #[test]
    fn staged_source_excluded_from_explicit_source_scope() {
        let mut manifest = make_manifest_for_sources();
        let mut staged = make_source_entry(SourceKind::Textbook, vec![]);
        staged.status = SourceStatus::Staged;
        manifest
            .sources
            .insert("Textbooks/Zybooks/Ch07".into(), staged);

        let scope = WorkspaceScope::Source {
            source_ids: vec!["Textbooks/Zybooks/Ch07".into()],
        };
        let ids = sources_for_scope(&manifest, &scope, &[]);
        assert!(
            ids.is_empty(),
            "staged source must be excluded even when explicitly listed"
        );
    }

    // ── copy_sources_to_workspace / write_source_file ────────────────────────

    #[test]
    fn copy_sources_writes_source_file_to_workspace() {
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        write_file(vault.path(), "sources/sicp.md", "# SICP\nContent.\n");

        let mut manifest = make_manifest_for_sources();
        manifest.sources.insert(
            "sicp-ch01".into(),
            SourceEntry {
                path: "sources/sicp.md".into(),
                kind: SourceKind::Textbook,
                status: SourceStatus::Unprocessed,
                last_processed_at: None,
                heading_scheme: vec![],
                topics_updated: vec![],
                summary: None,
                tags: vec![],
                courses: vec![],
            },
        );

        let scope = WorkspaceScope::Source {
            source_ids: vec!["sicp-ch01".into()],
        };
        copy_sources_to_workspace(vault.path(), &manifest, &scope, &[], ws.path(), MAX_IMAGES)
            .unwrap();

        let dest = ws.path().join("sources/sicp-ch01.md");
        assert!(
            dest.exists(),
            "source file should be written to workspace sources/"
        );
        let content = std::fs::read_to_string(&dest).unwrap();
        assert!(
            content.contains("SICP"),
            "source content should appear in dest"
        );
        assert!(
            content.contains("sicp-ch01"),
            "source ID should appear in XML wrapper"
        );
    }

    fn scanned_exam_manifest(vault: &Path) -> Manifest {
        use crate::slides::tests::BLANK_PDF;
        write_file(vault, "sources/midterm.pdf", BLANK_PDF);
        let mut manifest = make_manifest_for_sources();
        manifest.sources.insert(
            "Exams/midterm".into(),
            SourceEntry {
                path: "sources/midterm.pdf".into(),
                ..make_source_entry(SourceKind::Other, vec![])
            },
        );
        manifest
    }

    #[test]
    fn scanned_source_pdf_is_rendered_when_processed_on_its_own() {
        use crate::slides::tests::have;
        if !have("pdftotext") || !have("pdftoppm") {
            eprintln!("skipping: poppler not installed");
            return;
        }
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        let manifest = scanned_exam_manifest(vault.path());

        let scope = WorkspaceScope::Source {
            source_ids: vec!["Exams/midterm".into()],
        };
        copy_sources_to_workspace(vault.path(), &manifest, &scope, &[], ws.path(), MAX_IMAGES)
            .unwrap();

        let content = std::fs::read_to_string(ws.path().join("sources/Exams/midterm.md")).unwrap();
        assert!(content.contains("_Scanned document"), "{content}");
        assert!(content.contains("the page images below are the content"));
        assert!(
            content.contains("_[Mostly visual — view `_images/Exams_midterm-p1.png`]_"),
            "{content}"
        );
        assert!(ws.path().join("_images/Exams_midterm-p1.png").exists());
    }

    #[test]
    fn scanned_source_pdf_is_not_rendered_in_other_workspaces() {
        use crate::slides::tests::have;
        if !have("pdftotext") {
            eprintln!("skipping: poppler not installed");
            return;
        }
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        let manifest = scanned_exam_manifest(vault.path());
        let sources_dir = ws.path().join("sources");
        std::fs::create_dir_all(&sources_dir).unwrap();

        write_source_file(
            vault.path(),
            "Exams/midterm",
            &manifest.sources["Exams/midterm"],
            &sources_dir,
            None,
        )
        .unwrap();

        let content = std::fs::read_to_string(sources_dir.join("Exams/midterm.md")).unwrap();
        assert!(
            content.contains("`csnotes process --source Exams/midterm`"),
            "{content}"
        );
        assert!(!ws.path().join("_images").exists());
    }

    #[test]
    fn copy_sources_skips_source_file_missing_on_disk() {
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();

        let mut manifest = make_manifest_for_sources();
        manifest.sources.insert(
            "ghost".into(),
            SourceEntry {
                path: "sources/ghost.md".into(), // does not exist on disk
                kind: SourceKind::Textbook,
                status: SourceStatus::Unprocessed,
                last_processed_at: None,
                heading_scheme: vec![],
                topics_updated: vec![],
                summary: None,
                tags: vec![],
                courses: vec![],
            },
        );

        let scope = WorkspaceScope::Source {
            source_ids: vec!["ghost".into()],
        };
        copy_sources_to_workspace(vault.path(), &manifest, &scope, &[], ws.path(), MAX_IMAGES)
            .unwrap();

        assert!(
            !ws.path().join("sources/ghost.md").exists(),
            "missing vault file should be silently skipped"
        );
    }

    #[test]
    fn copy_sources_noop_when_scope_has_no_sources() {
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        let manifest = make_manifest_for_sources();
        let scope = WorkspaceScope::Source { source_ids: vec![] };
        copy_sources_to_workspace(vault.path(), &manifest, &scope, &[], ws.path(), MAX_IMAGES)
            .unwrap();
        assert!(
            !ws.path().join("sources").exists(),
            "sources/ dir should not be created when there is nothing to write"
        );
    }

    #[test]
    fn sources_index_lists_present_sources_with_metadata() {
        let tmp = TempDir::new().unwrap();
        let mut manifest = make_manifest_for_sources();
        manifest.sources.insert(
            "Textbooks/SICP/Ch01".into(),
            SourceEntry {
                path: String::new(),
                kind: SourceKind::Textbook,
                status: SourceStatus::Unprocessed,
                last_processed_at: None,
                heading_scheme: vec![],
                topics_updated: vec![],
                summary: Some("Building abstractions".into()),
                tags: vec!["lisp".into()],
                courses: vec!["CPSC5001".into()],
            },
        );

        let scope = WorkspaceScope::Source {
            source_ids: vec!["Textbooks/SICP/Ch01".into()],
        };
        write_sources_index(&manifest, &scope, &[], tmp.path(), &HashMap::new()).unwrap();

        let content = std::fs::read_to_string(tmp.path().join("_sources_index.md")).unwrap();
        assert!(content.contains("Textbooks/SICP/Ch01"));
        assert!(content.contains("textbook"));
        assert!(content.contains("CPSC5001"));
        assert!(content.contains("Building abstractions"));
        assert!(content.contains("lisp"));
    }

    fn make_ai_conversation_source(path: &str) -> SourceEntry {
        SourceEntry {
            path: path.to_string(),
            kind: SourceKind::AiConversation,
            status: crate::manifest::SourceStatus::Unprocessed,
            last_processed_at: None,
            heading_scheme: vec![],
            topics_updated: vec![],
            summary: Some("Complexity discussion".into()),
            tags: vec!["algorithms".into()],
            courses: vec![],
        }
    }

    fn example_sidecar_json() -> &'static str {
        r#"{
          "source_file": "Gemini/chat.md",
          "word_count": 4450,
          "total_turns": 2,
          "overall_summary": "Setting up a defensive Java environment",
          "global_tags": ["java", "java/concepts/defensive-programming"],
          "turns": [
            {
              "turn_index": 1,
              "line_range": { "start": 12, "end": 167, "prompt_start": 12, "response_start": 14 },
              "prompt_preview": "> **Cyrus:** I want a rigorous Java setup",
              "summary": {
                "user_query": "User wants a defensive Java dev environment.",
                "assistant_response": "Outlined strict compiler flags and Maven.",
                "key_takeaway": "Use -Xlint:all and -Werror from day one."
              },
              "tags": ["java/concepts/defensive-programming"],
              "concepts_discussed": ["Maven", "Checkstyle", "Compiler Flags"]
            },
            {
              "turn_index": 2,
              "line_range": { "start": 168, "end": 293, "prompt_start": 170, "response_start": 172 },
              "prompt_preview": "> **Cyrus:** Tell me more about the Scanner wrapper",
              "summary": {
                "user_query": "User asks about Scanner guardrails.",
                "assistant_response": "Explained hasNext() validation and nextLine() parsing.",
                "key_takeaway": "Read line-by-line to avoid buffer management bugs."
              },
              "tags": ["java/stdlib/scanner"],
              "concepts_discussed": ["Scanner", "Input Validation", "Buffer Management"]
            }
          ]
        }"#
    }

    #[test]
    fn sidecar_json_ingested_writes_markdown_index() {
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        write_file(
            vault.path(),
            "sources/AI-Conversations/Gemini/chat.md",
            "Conversation content.\n",
        );
        write_file(
            vault.path(),
            "sources/AI-Conversations/Gemini/chat.json",
            example_sidecar_json(),
        );

        let mut manifest = make_manifest_for_sources();
        manifest.sources.insert(
            "AI-Conversations/Gemini/chat".into(),
            make_ai_conversation_source("sources/AI-Conversations/Gemini/chat.md"),
        );

        let scope = WorkspaceScope::Source {
            source_ids: vec!["AI-Conversations/Gemini/chat".into()],
        };
        let sidecars =
            copy_sources_to_workspace(vault.path(), &manifest, &scope, &[], ws.path(), MAX_IMAGES)
                .unwrap();

        assert!(
            sidecars.contains_key("AI-Conversations/Gemini/chat"),
            "sidecar meta should be returned"
        );
        let meta = &sidecars["AI-Conversations/Gemini/chat"];
        assert_eq!(meta.word_count, 4450);
        assert_eq!(meta.total_turns, 2);
        assert_eq!(
            meta.overall_summary,
            "Setting up a defensive Java environment"
        );

        let index_path = ws
            .path()
            .join("sources/AI-Conversations/Gemini/chat_index.md");
        assert!(
            index_path.exists(),
            "rendered markdown sidecar should be written"
        );
        let md = std::fs::read_to_string(&index_path).unwrap();
        assert!(
            md.contains("## Turn 1"),
            "markdown should have turn headers"
        );
        assert!(md.contains("lines 12–167"), "turn line range should appear");
        assert!(md.contains("Maven"), "concepts should appear");
        assert!(
            md.contains("Read line-by-line"),
            "takeaway from turn 2 should appear"
        );
        assert!(
            md.contains("chat.md"),
            "pointer to full source should appear"
        );
    }

    #[test]
    fn no_sidecar_when_json_absent() {
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        write_file(
            vault.path(),
            "sources/AI-Conversations/Gemini/chat.md",
            "Content.\n",
        );
        // No .json file present.

        let mut manifest = make_manifest_for_sources();
        manifest.sources.insert(
            "AI-Conversations/Gemini/chat".into(),
            make_ai_conversation_source("sources/AI-Conversations/Gemini/chat.md"),
        );

        let scope = WorkspaceScope::Source {
            source_ids: vec!["AI-Conversations/Gemini/chat".into()],
        };
        let sidecars =
            copy_sources_to_workspace(vault.path(), &manifest, &scope, &[], ws.path(), MAX_IMAGES)
                .unwrap();

        assert!(sidecars.is_empty(), "no sidecar meta when json is absent");
        assert!(
            !ws.path()
                .join("sources/AI-Conversations/Gemini/chat_index.md")
                .exists(),
            "no markdown sidecar written when json absent"
        );
    }

    #[test]
    fn no_sidecar_for_textbook_even_with_json() {
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        write_file(
            vault.path(),
            "sources/Textbooks/SICP/Ch01.md",
            "Chapter content.\n",
        );
        write_file(
            vault.path(),
            "sources/Textbooks/SICP/Ch01.json",
            example_sidecar_json(),
        );

        let mut manifest = make_manifest_for_sources();
        manifest.sources.insert(
            "Textbooks/SICP/Ch01".into(),
            SourceEntry {
                path: "sources/Textbooks/SICP/Ch01.md".into(),
                kind: SourceKind::Textbook,
                status: crate::manifest::SourceStatus::Unprocessed,
                last_processed_at: None,
                heading_scheme: vec![],
                topics_updated: vec![],
                summary: None,
                tags: vec![],
                courses: vec![],
            },
        );

        let scope = WorkspaceScope::Source {
            source_ids: vec!["Textbooks/SICP/Ch01".into()],
        };
        let sidecars =
            copy_sources_to_workspace(vault.path(), &manifest, &scope, &[], ws.path(), MAX_IMAGES)
                .unwrap();

        assert!(
            sidecars.is_empty(),
            "json sidecar should only be ingested for AiConversation sources"
        );
        assert!(!ws
            .path()
            .join("sources/Textbooks/SICP/Ch01_index.md")
            .exists(),);
    }

    #[test]
    fn sources_index_uses_sidecar_summary_and_word_count() {
        let tmp = TempDir::new().unwrap();
        let mut manifest = make_manifest_for_sources();
        manifest.sources.insert(
            "AI-Conversations/Gemini/chat".into(),
            make_ai_conversation_source(""),
        );

        let scope = WorkspaceScope::Source {
            source_ids: vec!["AI-Conversations/Gemini/chat".into()],
        };
        let mut sidecars = HashMap::new();
        sidecars.insert(
            "AI-Conversations/Gemini/chat".to_string(),
            SidecarMeta {
                word_count: 4450,
                total_turns: 2,
                overall_summary: "Setting up a defensive Java environment".into(),
            },
        );
        write_sources_index(&manifest, &scope, &[], tmp.path(), &sidecars).unwrap();

        let content = std::fs::read_to_string(tmp.path().join("_sources_index.md")).unwrap();
        assert!(
            content.contains("Setting up a defensive Java environment"),
            "overall_summary should appear"
        );
        assert!(content.contains("~4450 words"), "word count should appear");
        assert!(content.contains("2 turns"), "turn count should appear");
        assert!(
            content.contains("_index.md"),
            "pointer to sidecar should appear"
        );
    }

    #[test]
    fn render_sidecar_md_includes_all_turn_fields() {
        let sidecar: ConversationSidecar = serde_json::from_str(example_sidecar_json()).unwrap();
        let md = render_sidecar_md("AI-Conversations/Gemini/chat", &sidecar);
        assert!(md.contains("## Turn 1"));
        assert!(md.contains("## Turn 2"));
        assert!(md.contains("lines 12–167"));
        assert!(md.contains("Scanner"));
        assert!(md.contains("Read line-by-line"));
        assert!(md.contains("chat.md"));
    }

    // ── wrap_session_inputs ───────────────────────────────────────────────────

    fn make_session_entry() -> SessionEntry {
        SessionEntry {
            date: chrono::NaiveDate::from_ymd_opt(2026, 1, 10).unwrap(),
            course: "CS101".into(),
            filename_format: "{course}-{mm}-{dd}".into(),
            raw_note: "notes/raw.md".into(),
            recording_exports: vec![],
            artifacts: vec![],
            recording_missing: false,
            status: SessionStatus::Processed,
            processed_at: None,
            started_at: None,
            topics_updated: vec![],
        }
    }

    fn ws_file(ws: &std::path::Path, input_path: &str) -> std::path::PathBuf {
        ws.join(format!("input_{}.md", sanitise(input_path)))
    }

    #[test]
    fn wrap_session_inputs_transcript_tag() {
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        write_file(
            vault.path(),
            "recordings/t.md",
            "# Transcript\nFull text.\n",
        );
        let mut entry = make_session_entry();
        entry.recording_exports.push(RecordingExport {
            path: "recordings/t.md".into(),
            kind: RecordingKind::Transcript,
        });
        wrap_session_inputs(vault.path(), &entry, ws.path(), MAX_IMAGES).unwrap();
        let content = std::fs::read_to_string(ws_file(ws.path(), "recordings/t.md")).unwrap();
        assert!(
            content.contains("<recording_transcript"),
            "Transcript kind must produce recording_transcript tag, got: {content}"
        );
    }

    #[test]
    fn wrap_session_inputs_summary_tag() {
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        write_file(vault.path(), "recordings/s.md", "# Summary\nKey points.\n");
        let mut entry = make_session_entry();
        entry.recording_exports.push(RecordingExport {
            path: "recordings/s.md".into(),
            kind: RecordingKind::Summary,
        });
        wrap_session_inputs(vault.path(), &entry, ws.path(), MAX_IMAGES).unwrap();
        let content = std::fs::read_to_string(ws_file(ws.path(), "recordings/s.md")).unwrap();
        assert!(
            content.contains("<recording_summary"),
            "Summary kind must produce recording_summary tag, got: {content}"
        );
    }

    #[test]
    fn wrap_session_inputs_mindmap_tag() {
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        write_file(vault.path(), "recordings/m.md", "# Mindmap\nNodes.\n");
        let mut entry = make_session_entry();
        entry.recording_exports.push(RecordingExport {
            path: "recordings/m.md".into(),
            kind: RecordingKind::Mindmap,
        });
        wrap_session_inputs(vault.path(), &entry, ws.path(), MAX_IMAGES).unwrap();
        let content = std::fs::read_to_string(ws_file(ws.path(), "recordings/m.md")).unwrap();
        assert!(
            content.contains("<recording_mindmap"),
            "Mindmap kind must produce recording_mindmap tag, got: {content}"
        );
    }

    #[test]
    fn wrap_session_inputs_skips_missing_recording() {
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        // File is NOT written to vault
        let mut entry = make_session_entry();
        entry.recording_exports.push(RecordingExport {
            path: "recordings/missing.md".into(),
            kind: RecordingKind::Transcript,
        });
        wrap_session_inputs(vault.path(), &entry, ws.path(), MAX_IMAGES).unwrap();
        assert!(
            !ws_file(ws.path(), "recordings/missing.md").exists(),
            "missing recording export must be silently skipped"
        );
    }

    #[test]
    fn wrap_session_inputs_code_artifact_tag() {
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        write_file(vault.path(), "artifacts/hello.py", "print('hello')\n");
        let mut entry = make_session_entry();
        entry.artifacts.push(ArtifactEntry {
            path: "artifacts/hello.py".into(),
            kind: ArtifactKind::Code,
        });
        wrap_session_inputs(vault.path(), &entry, ws.path(), MAX_IMAGES).unwrap();
        let content = std::fs::read_to_string(ws_file(ws.path(), "artifacts/hello.py")).unwrap();
        assert!(
            content.contains("<instructor_code_sample"),
            "Code artifact must produce instructor_code_sample tag, got: {content}"
        );
    }

    #[test]
    fn wrap_session_inputs_skips_missing_artifact() {
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        let mut entry = make_session_entry();
        entry.artifacts.push(ArtifactEntry {
            path: "artifacts/ghost.md".into(),
            kind: ArtifactKind::Slides,
        });
        wrap_session_inputs(vault.path(), &entry, ws.path(), MAX_IMAGES).unwrap();
        assert!(
            !ws_file(ws.path(), "artifacts/ghost.md").exists(),
            "missing artifact must be silently skipped"
        );
    }

    #[test]
    fn wrap_session_inputs_skips_non_text_artifact() {
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        write_file(vault.path(), "artifacts/slides.pdf", "%PDF binary\n");
        let mut entry = make_session_entry();
        entry.artifacts.push(ArtifactEntry {
            path: "artifacts/slides.pdf".into(),
            kind: ArtifactKind::Slides,
        });
        wrap_session_inputs(vault.path(), &entry, ws.path(), MAX_IMAGES).unwrap();
        assert!(
            !ws_file(ws.path(), "artifacts/slides.pdf").exists(),
            "non-text (pdf) artifact must be silently skipped"
        );
    }

    #[test]
    fn wrap_session_inputs_copies_image_artifact() {
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        write_file(vault.path(), "artifacts/board.png", "png bytes");
        let mut entry = make_session_entry();
        entry.artifacts.push(ArtifactEntry {
            path: "artifacts/board.png".into(),
            kind: ArtifactKind::Other,
        });
        wrap_session_inputs(vault.path(), &entry, ws.path(), MAX_IMAGES).unwrap();

        let image = ws.path().join("_images/artifacts_board_png.png");
        assert_eq!(std::fs::read_to_string(&image).unwrap(), "png bytes");
        assert!(std::fs::metadata(&image).unwrap().permissions().readonly());
        let pointer = std::fs::read_to_string(ws_file(ws.path(), "artifacts/board.png")).unwrap();
        assert!(pointer.contains("<artifact_image"), "got: {pointer}");
        assert!(
            pointer.contains("`_images/artifacts_board_png.png`"),
            "got: {pointer}"
        );
    }

    #[test]
    fn wrap_session_inputs_treats_jpeg_named_pdf_as_image() {
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        let path = vault.path().join("artifacts/Midterm.pdf");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"\xFF\xD8\xFF\xE1\x00\xBEExif rest of jpeg").unwrap();
        let mut entry = make_session_entry();
        entry.artifacts.push(ArtifactEntry {
            path: "artifacts/Midterm.pdf".into(),
            kind: ArtifactKind::Other,
        });
        wrap_session_inputs(vault.path(), &entry, ws.path(), MAX_IMAGES).unwrap();

        let image = ws.path().join("_images/artifacts_Midterm_pdf.jpg");
        assert_eq!(
            std::fs::read(&image).unwrap(),
            std::fs::read(&path).unwrap()
        );
        let pointer = std::fs::read_to_string(ws_file(ws.path(), "artifacts/Midterm.pdf")).unwrap();
        assert!(pointer.contains("<artifact_image"), "got: {pointer}");
        assert!(
            pointer.contains("`_images/artifacts_Midterm_pdf.jpg`"),
            "got: {pointer}"
        );
    }

    #[test]
    fn write_source_file_skips_jpeg_named_pdf() {
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        let path = vault.path().join("sources/scan.pdf");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"\xFF\xD8\xFF\xE0\x00\x10JFIF").unwrap();
        let entry = SourceEntry {
            path: "sources/scan.pdf".into(),
            ..make_source_entry(SourceKind::Other, vec![])
        };
        let sources_dir = ws.path().join("sources");
        std::fs::create_dir_all(&sources_dir).unwrap();
        let meta =
            write_source_file(vault.path(), "Exams/scan", &entry, &sources_dir, None).unwrap();
        assert!(meta.is_none());
        assert!(!sources_dir.join("Exams/scan.md").exists());
    }

    #[test]
    fn wrap_session_inputs_skips_image_artifact_over_cap() {
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        for i in 0..crate::slides::MAX_IMAGES_PER_WORKSPACE {
            write_file(ws.path(), &format!("_images/prior-{i}.png"), "x");
        }
        write_file(vault.path(), "artifacts/board.png", "png bytes");
        let mut entry = make_session_entry();
        entry.artifacts.push(ArtifactEntry {
            path: "artifacts/board.png".into(),
            kind: ArtifactKind::Other,
        });
        wrap_session_inputs(vault.path(), &entry, ws.path(), MAX_IMAGES).unwrap();
        assert!(!ws.path().join("_images/artifacts_board_png.png").exists());
        assert!(!ws_file(ws.path(), "artifacts/board.png").exists());
    }

    #[test]
    fn wrap_session_inputs_raised_cap_admits_more_images() {
        use crate::slides::tests::{have, BLANK_PDF};
        if !have("pdftotext") || !have("pdftoppm") {
            eprintln!("skipping: poppler not installed");
            return;
        }
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        for i in 0..MAX_IMAGES {
            write_file(ws.path(), &format!("_images/prior-{i}.png"), "x");
        }
        write_file(vault.path(), "artifacts/exam.pdf", BLANK_PDF);
        let mut entry = make_session_entry();
        entry.artifacts.push(ArtifactEntry {
            path: "artifacts/exam.pdf".into(),
            kind: ArtifactKind::Other,
        });
        wrap_session_inputs(vault.path(), &entry, ws.path(), MAX_IMAGES + 1).unwrap();
        assert!(ws.path().join("_images/artifacts_exam_pdf-p1.png").exists());
    }

    #[test]
    fn wrap_session_inputs_renders_visual_pdf_slide() {
        use crate::slides::tests::{have, BLANK_PDF};
        if !have("pdftotext") || !have("pdftoppm") {
            eprintln!("skipping: poppler not installed");
            return;
        }
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        write_file(vault.path(), "artifacts/deck.pdf", BLANK_PDF);
        let mut entry = make_session_entry();
        entry.artifacts.push(ArtifactEntry {
            path: "artifacts/deck.pdf".into(),
            kind: ArtifactKind::Slides,
        });
        wrap_session_inputs(vault.path(), &entry, ws.path(), MAX_IMAGES).unwrap();

        let input = std::fs::read_to_string(ws_file(ws.path(), "artifacts/deck.pdf")).unwrap();
        assert!(
            input.contains("_[Mostly visual — view `_images/artifacts_deck_pdf-p1.png`]_"),
            "got: {input}"
        );
        assert!(ws.path().join("_images/artifacts_deck_pdf-p1.png").exists());
    }

    #[test]
    fn wrap_session_inputs_includes_text_artifact() {
        let vault = TempDir::new().unwrap();
        let ws = TempDir::new().unwrap();
        write_file(
            vault.path(),
            "artifacts/notes.md",
            "# Lecture Notes\nContent.\n",
        );
        let mut entry = make_session_entry();
        entry.artifacts.push(ArtifactEntry {
            path: "artifacts/notes.md".into(),
            kind: ArtifactKind::Slides,
        });
        wrap_session_inputs(vault.path(), &entry, ws.path(), MAX_IMAGES).unwrap();
        assert!(
            ws_file(ws.path(), "artifacts/notes.md").exists(),
            "text artifact (.md) must be included in workspace"
        );
    }

    // ── merge_back ────────────────────────────────────────────────────────────

    #[test]
    fn merge_back_copies_new_files_to_vault() {
        let ws = TempDir::new().unwrap();
        let vault = TempDir::new().unwrap();

        write_file(ws.path(), "_synthetic/java/java.md", "index");
        write_file(ws.path(), "_synthetic/java/foo.md", "atomic");

        merge_back(ws.path(), vault.path(), "_synthetic", &[], None).unwrap();

        assert!(vault.path().join("_synthetic/java/java.md").exists());
        assert!(vault.path().join("_synthetic/java/foo.md").exists());
    }

    #[test]
    fn merge_back_removes_file_not_in_workspace() {
        let ws = TempDir::new().unwrap();
        let vault = TempDir::new().unwrap();

        // Vault has a stale file from a previous rename.
        write_file(vault.path(), "_synthetic/old-topic/old-topic.md", "stale");
        write_file(vault.path(), "_synthetic/old-topic/note.md", "stale");
        // Workspace has the renamed topic.
        write_file(ws.path(), "_synthetic/new-topic/new-topic.md", "index");
        write_file(ws.path(), "_synthetic/new-topic/note.md", "atomic");

        let ops = [op(serde_json::json!({
            "op": "rename_topic", "from": "old-topic", "to": "new-topic", "reason": "r"
        }))];
        merge_back(ws.path(), vault.path(), "_synthetic", &ops, None).unwrap();

        assert!(
            !vault.path().join("_synthetic/old-topic").exists(),
            "stale topic folder should be removed"
        );
        assert!(vault
            .path()
            .join("_synthetic/new-topic/new-topic.md")
            .exists());
        assert!(vault.path().join("_synthetic/new-topic/note.md").exists());
    }

    #[test]
    fn merge_back_removes_stale_atomic_after_rename_atomic() {
        let ws = TempDir::new().unwrap();
        let vault = TempDir::new().unwrap();

        // Vault had old-name.md; workspace has new-name.md after rename_atomic.
        write_file(vault.path(), "_synthetic/java/java.md", "index");
        write_file(vault.path(), "_synthetic/java/old-name.md", "stale");
        write_file(ws.path(), "_synthetic/java/java.md", "index");
        write_file(ws.path(), "_synthetic/java/new-name.md", "updated");

        let ops = [op(serde_json::json!({
            "op": "rename_atomic", "path": "_synthetic/java/old-name.md",
            "new_slug": "new-name", "new_title": "New Name", "reason": "r"
        }))];
        merge_back(ws.path(), vault.path(), "_synthetic", &ops, None).unwrap();

        assert!(
            !vault.path().join("_synthetic/java/old-name.md").exists(),
            "old-name.md should be removed"
        );
        assert!(vault.path().join("_synthetic/java/new-name.md").exists());
    }

    #[test]
    fn merge_back_keeps_files_present_in_both() {
        let ws = TempDir::new().unwrap();
        let vault = TempDir::new().unwrap();

        write_file(vault.path(), "_synthetic/cs/cs.md", "old content");
        write_file(ws.path(), "_synthetic/cs/cs.md", "new content");

        merge_back(ws.path(), vault.path(), "_synthetic", &[], None).unwrap();

        let content = std::fs::read_to_string(vault.path().join("_synthetic/cs/cs.md")).unwrap();
        assert_eq!(content, "new content");
    }

    fn op(v: serde_json::Value) -> Op {
        serde_json::from_value(v).unwrap()
    }

    /// Regression (#199): the OS swept files out of the workspace while the
    /// session was open.  Merge-back must refuse and leave the vault intact
    /// instead of treating every missing note as a deletion.
    #[test]
    fn merge_back_refuses_when_workspace_lost_notes() {
        let ws = TempDir::new().unwrap();
        let vault = TempDir::new().unwrap();

        write_file(vault.path(), "_synthetic/cs/cs.md", "index");
        write_file(vault.path(), "_synthetic/cs/sorting.md", "precious");
        write_file(vault.path(), "_synthetic/math/sets.md", "precious");
        // Workspace only kept the file the AI touched recently.
        write_file(ws.path(), "_synthetic/cs/cs.md", "index v2");

        let started = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        let err = merge_back(ws.path(), vault.path(), "_synthetic", &[], Some(started))
            .unwrap_err()
            .to_string();
        assert!(err.contains("_synthetic/cs/sorting.md"), "{err}");
        assert!(err.contains("_synthetic/math/sets.md"), "{err}");

        // Nothing in the vault changed — not even the surviving file.
        let read = |rel: &str| std::fs::read_to_string(vault.path().join(rel)).unwrap();
        assert_eq!(read("_synthetic/cs/cs.md"), "index");
        assert_eq!(read("_synthetic/cs/sorting.md"), "precious");
        assert_eq!(read("_synthetic/math/sets.md"), "precious");
    }

    #[test]
    fn merge_back_refuses_when_workspace_synthetic_dir_missing() {
        let ws = TempDir::new().unwrap();
        let vault = TempDir::new().unwrap();
        write_file(vault.path(), "_synthetic/cs/cs.md", "precious");

        assert!(merge_back(ws.path(), vault.path(), "_synthetic", &[], None).is_err());
        assert!(vault.path().join("_synthetic/cs/cs.md").exists());
    }

    /// A vault note edited/created during the session (newer than the session
    /// start) that isn't in the workspace is kept, not deleted, and doesn't
    /// block the merge.
    #[test]
    fn merge_back_keeps_vault_files_changed_during_session() {
        let ws = TempDir::new().unwrap();
        let vault = TempDir::new().unwrap();
        let started = std::time::SystemTime::now() - std::time::Duration::from_secs(60);

        write_file(vault.path(), "_synthetic/cs/user-added.md", "mine");
        write_file(ws.path(), "_synthetic/cs/cs.md", "index");

        merge_back(ws.path(), vault.path(), "_synthetic", &[], Some(started)).unwrap();

        assert!(vault.path().join("_synthetic/cs/user-added.md").exists());
        assert!(vault.path().join("_synthetic/cs/cs.md").exists());
    }

    /// Ops only authorise removal under their own source paths.
    #[test]
    fn merge_back_op_authorises_only_its_own_source() {
        let ws = TempDir::new().unwrap();
        let vault = TempDir::new().unwrap();

        write_file(vault.path(), "_synthetic/java/old-name.md", "stale");
        write_file(vault.path(), "_synthetic/java/other.md", "precious");
        write_file(ws.path(), "_synthetic/java/new-name.md", "renamed");

        let ops = [op(serde_json::json!({
            "op": "rename_atomic", "path": "_synthetic/java/old-name.md",
            "new_slug": "new-name", "new_title": "New Name", "reason": "r"
        }))];
        let err = merge_back(ws.path(), vault.path(), "_synthetic", &ops, None).unwrap_err();
        assert!(err.to_string().contains("_synthetic/java/other.md"));
        assert!(vault.path().join("_synthetic/java/old-name.md").exists());
        assert!(vault.path().join("_synthetic/java/other.md").exists());
    }

    // ── WorkspaceScope::Course tests ──────────────────────────────────────────

    fn make_processed_session(course: &str, date: &str) -> crate::manifest::SessionEntry {
        use crate::manifest::SessionStatus;
        crate::manifest::SessionEntry {
            course: course.into(),
            date: date.parse().unwrap(),
            raw_note: format!("notes/{}-{}.md", course, date),
            recording_exports: vec![],
            artifacts: vec![],
            status: SessionStatus::Processed,
            recording_missing: false,
            filename_format: "{course}-{mm}-{dd}".into(),
            processed_at: None,
            started_at: None,
            topics_updated: vec![],
        }
    }

    fn make_manifest_at(vault_root: &std::path::Path) -> Manifest {
        Manifest::empty(
            vault_root.to_path_buf(),
            ManifestConfig {
                raw_dir: "notes".into(),
                recordings_dir: "recordings".into(),
                artifacts_dir: "artifacts".into(),
                sources_dir: "sources".into(),
                synthetic_dir: "_synthetic".into(),
                generated_dir: "_generated".into(),
                filename_format: "{course}-{mm}-{dd}".into(),
                default_backend: AiBackend::Mock,
                skill_variant: SkillVariant::Claude,
                snapshot_mode: SnapshotMode::PreMerge,
            },
        )
    }

    #[test]
    fn sources_for_scope_course_includes_course_tagged_textbook() {
        let mut manifest = make_manifest_for_sources();
        manifest.sources.insert(
            "Textbooks/SICP/Ch01".into(),
            make_source_entry(SourceKind::Textbook, vec!["CPSC5001".into()]),
        );
        manifest.sources.insert(
            "Textbooks/TAPL/Ch01".into(),
            make_source_entry(SourceKind::Textbook, vec!["CPSC5002".into()]),
        );
        manifest.sources.insert(
            "AI-Conversations/Gemini/sorting".into(),
            make_source_entry(SourceKind::AiConversation, vec![]),
        );

        let scope = WorkspaceScope::Course {
            course: "CPSC5001".into(),
        };
        let ids = sources_for_scope(&manifest, &scope, &[]);

        assert!(
            ids.contains(&"Textbooks/SICP/Ch01"),
            "SICP (CPSC5001) included"
        );
        assert!(
            !ids.contains(&"Textbooks/TAPL/Ch01"),
            "TAPL (CPSC5002) excluded"
        );
        assert!(
            ids.contains(&"AI-Conversations/Gemini/sorting"),
            "AI conversation always included"
        );
    }

    #[test]
    fn sources_for_scope_course_excludes_staged() {
        let mut manifest = make_manifest_for_sources();
        let mut staged = make_source_entry(SourceKind::Textbook, vec![]);
        staged.status = SourceStatus::Staged;
        manifest
            .sources
            .insert("Textbooks/Staged/Ch01".into(), staged);
        manifest.sources.insert(
            "Textbooks/Active/Ch01".into(),
            make_source_entry(SourceKind::Textbook, vec![]),
        );

        let scope = WorkspaceScope::Course {
            course: "CPSC5001".into(),
        };
        let ids = sources_for_scope(&manifest, &scope, &[]);

        assert!(!ids.contains(&"Textbooks/Staged/Ch01"), "staged excluded");
        assert!(
            ids.contains(&"Textbooks/Active/Ch01"),
            "untagged textbook included"
        );
    }

    #[test]
    fn course_sessions_newest_first_orders_and_filters() {
        use crate::manifest::SessionStatus;
        let mut manifest = make_manifest_at(std::path::Path::new("/tmp"));
        for date in ["2026-10-01", "2026-10-15", "2026-10-08"] {
            manifest.sessions.insert(
                format!("CPSC5005-{date}"),
                make_processed_session("CPSC5005", date),
            );
        }
        manifest.sessions.insert("CPSC5005-2026-10-22".into(), {
            let mut s = make_processed_session("CPSC5005", "2026-10-22");
            s.status = SessionStatus::Unprocessed;
            s
        });
        manifest.sessions.insert(
            "CPSC5002-2026-10-20".into(),
            make_processed_session("CPSC5002", "2026-10-20"),
        );

        let dates: Vec<String> = course_sessions_newest_first(&manifest, "CPSC5005")
            .iter()
            .map(|e| e.date.to_string())
            .collect();
        assert_eq!(dates, vec!["2026-10-15", "2026-10-08", "2026-10-01"]);
    }

    #[test]
    fn course_sessions_for_assembly_only_includes_processed() {
        // Verify the filtering logic used inside assemble() for Course scope:
        // only Processed sessions for the given course should be collected.
        use crate::manifest::SessionStatus;
        let mut manifest = make_manifest_at(std::path::Path::new("/tmp"));
        manifest.sessions.insert(
            "CPSC5001-2026-01-10".into(),
            make_processed_session("CPSC5001", "2026-01-10"),
        );
        manifest.sessions.insert("CPSC5001-2026-01-17".into(), {
            let mut s = make_processed_session("CPSC5001", "2026-01-17");
            s.status = SessionStatus::Unprocessed;
            s
        });
        manifest.sessions.insert(
            "CPSC5002-2026-01-10".into(),
            make_processed_session("CPSC5002", "2026-01-10"),
        );

        let course = "CPSC5001";
        let included: Vec<_> = manifest
            .sessions
            .iter()
            .filter(|(_, e)| e.course == course && e.status == SessionStatus::Processed)
            .map(|(id, _)| id.as_str())
            .collect();

        assert!(
            included.contains(&"CPSC5001-2026-01-10"),
            "processed CPSC5001 session included"
        );
        assert!(
            !included.contains(&"CPSC5001-2026-01-17"),
            "unprocessed session excluded"
        );
        assert!(
            !included.contains(&"CPSC5002-2026-01-10"),
            "other course excluded"
        );
    }

    #[test]
    fn session_md_lists_images_only_when_present() {
        use crate::config::{AiBackend, SkillVariant, SnapshotMode, VaultConfig};
        use crate::manifest::{Manifest, ManifestConfig};

        let ws = TempDir::new().unwrap();
        let vault = TempDir::new().unwrap();

        let cfg: VaultConfig = serde_json::from_str("{}").unwrap();
        let manifest = Manifest::empty(
            vault.path().to_path_buf(),
            ManifestConfig {
                raw_dir: "notes".into(),
                recordings_dir: "recordings".into(),
                artifacts_dir: "artifacts".into(),
                sources_dir: "sources".into(),
                synthetic_dir: "_synthetic".into(),
                generated_dir: "_generated".into(),
                filename_format: "{course}-{mm}-{dd}".into(),
                default_backend: AiBackend::Mock,
                skill_variant: SkillVariant::Claude,
                snapshot_mode: SnapshotMode::PreMerge,
            },
        );

        let params = WorkspaceParams {
            vault_root: vault.path(),
            config: &cfg,
            manifest: &manifest,
            run_id: "test-run",
            scope: WorkspaceScope::Course {
                course: "CPSC5002".to_string(),
            },
            skill_variant: SkillVariant::CourseReview,
            backend_kind: AiBackend::Mock,
            dry_run: false,
            include_resources: vec![],
            max_images: MAX_IMAGES,
        };

        render_session_md(&params, ws.path(), &[]).unwrap();
        let session_md = std::fs::read_to_string(ws.path().join("_session.md")).unwrap();
        assert!(!session_md.contains("## Images"), "no images, no section");

        write_file(ws.path(), "_images/deck-p3.png", "x");
        write_file(ws.path(), "_images/board.png", "x");
        render_session_md(&params, ws.path(), &[]).unwrap();
        let session_md = std::fs::read_to_string(ws.path().join("_session.md")).unwrap();
        assert!(
            session_md.contains("## Images\n- 2 image(s) in `_images/`"),
            "got:\n{session_md}"
        );
    }

    #[test]
    fn course_session_md_includes_journal_path() {
        use crate::config::{AiBackend, SkillVariant, SnapshotMode, VaultConfig};
        use crate::manifest::{Manifest, ManifestConfig};

        let ws = TempDir::new().unwrap();
        let vault = TempDir::new().unwrap();

        let cfg: VaultConfig = serde_json::from_str("{}").unwrap();
        let manifest = Manifest::empty(
            vault.path().to_path_buf(),
            ManifestConfig {
                raw_dir: "notes".into(),
                recordings_dir: "recordings".into(),
                artifacts_dir: "artifacts".into(),
                sources_dir: "sources".into(),
                synthetic_dir: "_synthetic".into(),
                generated_dir: "_generated".into(),
                filename_format: "{course}-{mm}-{dd}".into(),
                default_backend: AiBackend::Mock,
                skill_variant: SkillVariant::Claude,
                snapshot_mode: SnapshotMode::PreMerge,
            },
        );

        let params = WorkspaceParams {
            vault_root: vault.path(),
            config: &cfg,
            manifest: &manifest,
            run_id: "test-run",
            scope: WorkspaceScope::Course {
                course: "CPSC5002".to_string(),
            },
            skill_variant: SkillVariant::CourseReview,
            backend_kind: AiBackend::Mock,
            dry_run: false,
            include_resources: vec![],
            max_images: MAX_IMAGES,
        };

        render_session_md(&params, ws.path(), &[]).unwrap();

        let session_md = std::fs::read_to_string(ws.path().join("_session.md")).unwrap();
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let expected = format!("_journal/CPSC5002/review-{}.md", today);
        assert!(
            session_md.contains(&expected),
            "session.md should contain journal path {}, got:\n{}",
            expected,
            session_md
        );
    }

    // ── Guard hook script ─────────────────────────────────────────────────────

    /// Run the guard on `command`; returns the exit code, or None when
    /// python3 isn't available (test is then skipped).
    fn run_guard(command: &str) -> Option<i32> {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let tmp = TempDir::new().unwrap();
        let script = tmp.path().join("csnotes_guard.py");
        std::fs::write(&script, HOOK_GUARD_SCRIPT).unwrap();
        let mut child = Command::new("python3")
            .arg("-I")
            .arg(&script)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let input = serde_json::json!({ "tool_input": { "command": command } });
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        child.wait().ok()?.code()
    }

    #[test]
    fn shell_quote_survives_spaces_and_quotes() {
        assert_eq!(shell_quote("/a b/c"), "'/a b/c'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    /// Regression: the default macOS workspace dir is under
    /// `~/Library/Application Support`.  The generated hook command must run
    /// the guard from a path with spaces (and a quote) and allow a benign
    /// command, instead of failing with exit 2 and blocking everything.
    #[test]
    fn hook_command_runs_from_path_with_spaces() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("Application Support/it's/ws");
        std::fs::create_dir_all(&ws).unwrap();
        write_workspace_hooks(&ws).unwrap();

        let settings: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(ws.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        let hook_cmd = settings["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .to_string();

        let run = |command: &str| -> Option<i32> {
            let mut child = Command::new("sh")
                .arg("-c")
                .arg(&hook_cmd)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let input = serde_json::json!({ "tool_input": { "command": command } });
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.to_string().as_bytes())
                .unwrap();
            child.wait().ok()?.code()
        };
        let Some(code) = run("ls sources") else {
            eprintln!("skipping: sh/python3 unavailable");
            return;
        };
        assert_eq!(code, 0, "benign command blocked; hook command: {hook_cmd}");
        assert_eq!(
            run("rm _synthetic/java/a.md"),
            Some(2),
            "guard must still block"
        );
    }

    #[test]
    fn guard_allows_read_only_sed_and_unrelated_dash_i() {
        for cmd in [
            "sed -n 548,600p recordings/CPSC5005-10-01-transcript.md | grep -i heap",
            "sed -n 1,5p sources/Java-i-o.md",
            "sed -n 5p _session.md && rg -i foo .",
            "perl -ne 'print if /-i/' x.md",
            "grep -i foo _synthetic/java/x.md",
        ] {
            let Some(code) = run_guard(cmd) else { return };
            assert_eq!(code, 0, "should allow: {cmd}");
        }
    }

    #[test]
    fn guard_blocks_in_place_edits() {
        for cmd in [
            "sed -i '' s/a/b/ x.md",
            "sed -i.bak s/a/b/ x.md",
            "sed -E -i s/a/b/ x.md",
            "sed -ni p x.md",
            "/usr/bin/sed --in-place=.bak s/a/b/ x.md",
            "find . -name '*.md' -exec sed -i s/a/b/ {} +",
            "cat x | sed -i s/a/b/ y.md",
            "perl -pi -e s/a/b/ x.md",
            "perl -i -pe s/a/b/ x.md",
            "sed -i \"s/a/b x.md", // unbalanced quote → regex fallback
        ] {
            let Some(code) = run_guard(cmd) else { return };
            assert_eq!(code, 2, "should block: {cmd}");
        }
    }

    #[test]
    fn guard_still_blocks_mv_on_notes() {
        let Some(code) = run_guard("mv _synthetic/java/a.md _synthetic/java/b.md") else {
            return;
        };
        assert_eq!(code, 2);
    }
}
