//! The MCP server: one tool per irit capability, each call run as a subprocess and recorded.

use crate::external as x;
use crate::params::{self as p, Invocation};
use crate::record::{self, CallRecord, Run, RunLog, Status};
use crate::results;
use crate::validate::{self, Check, Ctx, Invalid};
use rmcp::handler::server::{router::tool::ToolRouter, wrapper::Parameters};
use rmcp::model::{CallToolResult, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const INSTRUCTIONS: &str = "Tools for sequencing-data housekeeping from the irit project: \
sheetgen (sample sheets from FASTQ folders, checked against a pipeline's schema), leanqc (read QC), \
isotable (one graded QC row per sample from tool outputs), assembly_stats (QUAST-style statistics: N50, L50, N90, GC, Ns), seqplan (isolates per sequencing run at a target coverage) and \
dblock_* (reference databases); \
plus the microbial isolate path with third-party tools: fastp (trimming), shovill (Illumina assembly), flye and \
medaka (nanopore/PacBio long-read assembly and polishing), bakta (annotation), checkm2 (completeness/contamination), gtdbprep_ani and gtdbtk_classify_wf (taxonomy), mlst (sequence type), \
amrfinder (AMRFinderPlus resistance genes), abricate (genes against its bundled databases: resistance, vfdb virulence, plasmidfinder replicons), \
hamronize and hamronize_summarize (abricate and AMRFinderPlus reports to one hAMRonization table), coverm_genome (isolate depth by read mapping) and kleborate (K. pneumoniae typing, virulence and resistance scores); and metagenomes to MAGs: megahit (assembly), coverm_contig (depth) and \
metabat2 or semibin2 (bins; several samples binned together: semibin2_concatenate, coverm_contig, semibin2 with multi), then checkm2, gtdbprep_ani (species) and gtdbprep_place (tree placement for the rest) and isotable mode mag on the bins; across samples, galah (dereplication), \
coverm_abundance (each genome's abundance in each sample) and cooccur (genomes that rise and fall together); sylph_profile profiles read sets against GTDB without assembly, \
or against the MAGs to estimate how much of each sample they account for. Check downloaded reads first with reads_verify. Those need the program installed (Bioconda) and, for bakta, \
checkm2, gtdbtk_classify_wf and amrfinder, a database (dblock_env shows dblock-managed paths); they can run for \
hours. Their results list `warnings` when the installed version isn't the one irit-mcp was checked against, and for warnings the tool printed that matter (read them). \
Separately, dock_* does molecular docking with AutoDock Vina (dock_env builds its tools once): \
dock_validate redocks a ligand whose crystal pose is known and reports the RMSD, and only once that passes does a dock_run score on \
that target mean anything. A Vina score is not a binding free energy; report every pose, not just the best. \
Parameters are checked before anything runs; unknown parameters are refused, so read each tool's schema \
instead of guessing flags. A tool that exits non-zero returns isError with its stderr: report it, \
don't carry on as if it worked. Every call is recorded with input/output SHA-256s in a run folder whose \
replay.sh re-runs the same commands without an AI; describe_run shows it. Relative paths are resolved \
against the server's working directory. Output paths must be inside the server's root folder (missing folders are created), and existing \
output files are only replaced when the call passes overwrite: true (ask the user first).";

/// Most of a tool's stderr is useful context for the agent, but cap it.
const STDERR_LIMIT: usize = 8000;
const ROW_LIMIT: usize = 1000;

pub struct Config {
    pub bin_dir: Option<PathBuf>,
    /// `--tool-path NAME=PATH`: where a third-party tool is, instead of searching PATH.
    pub tool_paths: HashMap<String, PathBuf>,
    pub runs_root: PathBuf,
    /// Working folder, write root and captured environment.
    pub ctx: Ctx,
    pub run_id: String,
}

struct State {
    run: Run,
    next_id: u32,
    versions: HashMap<PathBuf, Option<String>>,
}

/// Output targets of the calls running now. A call whose targets overlap one of them (same
/// path, or one inside the other) waits, so two calls never write the same files at once and
/// each call's output detection only sees its own writes.
#[derive(Default)]
struct Busy {
    active: Mutex<Vec<(u32, Vec<PathBuf>)>>,
    changed: tokio::sync::Notify,
}

struct Claim<'a> {
    busy: &'a Busy,
    id: u32,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.busy.active.lock().unwrap().retain(|(id, _)| *id != self.id);
        self.busy.changed.notify_waiters();
    }
}

fn overlaps(a: &[PathBuf], b: &[PathBuf]) -> bool {
    a.iter().any(|x| b.iter().any(|y| x.starts_with(y) || y.starts_with(x)))
}

impl Busy {
    async fn claim(&self, id: u32, targets: Vec<PathBuf>) -> Claim<'_> {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut active = self.active.lock().unwrap();
                if !active.iter().any(|(_, t)| overlaps(t, &targets)) {
                    active.push((id, targets));
                    return Claim { busy: self, id };
                }
            }
            notified.await;
        }
    }
}

#[derive(Clone)]
pub struct Irit {
    cfg: Arc<Config>,
    state: Arc<Mutex<State>>,
    busy: Arc<Busy>,
    tool_router: ToolRouter<Self>,
}

struct Done {
    record: CallRecord,
    stdout: Vec<u8>,
    stderr: String,
}

impl Done {
    fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

fn tail(s: &str, limit: usize) -> String {
    if s.len() <= limit {
        return s.to_string();
    }
    let mut start = s.len() - limit;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    format!("[...]{}", &s[start..])
}

/// The first non-empty line of `--version` (GTDB-Tk may add a "newer version available" line).
fn version_text(out: Option<std::process::Output>) -> Option<String> {
    let out = out.filter(|o| o.status.success())?;
    String::from_utf8_lossy(&out.stdout).lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_string)
}

/// Makes `link` point at `target`, replacing a symlink already there (the call's checks allowed it).
fn make_link(link: &Path, target: &Path) -> Result<(), String> {
    let err = |e: std::io::Error| format!("could not link {} to {}: {e}", link.display(), target.display());
    if std::fs::symlink_metadata(link).is_ok_and(|m| m.file_type().is_symlink()) {
        std::fs::remove_file(link).map_err(err)?;
    }
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link).map_err(err);
    #[cfg(not(unix))]
    return Err(format!("could not link {}: symlinks need a Unix system", link.display()));
}

/// What a `dock` call wrote: the poses, contacts and RMSDs from `results.json`, and the paths of
/// the report and the manifest. The report is a file to open, so it is given as a path, never
/// inlined. A run that exited 0 without a readable `results.json` is said so rather than summarized.
fn dock_results(out: &Path, v: &mut Value) {
    let results = out.join("results.json");
    match std::fs::read_to_string(&results).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
        Some(r) => v["results"] = r,
        None => v["results_unreadable"] = json!(results),
    }
    v["report_html"] = json!(out.join("report.html"));
    v["manifest"] = json!(out.join("manifest.json"));
    v["poses_file"] = json!(out.join("docked.pdbqt"));
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.is_file())
}

impl Irit {
    pub fn new(cfg: Config) -> Irit {
        let run = Run::new(&cfg.runs_root, &cfg.run_id);
        Irit {
            cfg: Arc::new(cfg),
            state: Arc::new(Mutex::new(State { run, next_id: 1, versions: HashMap::new() })),
            busy: Arc::new(Busy::default()),
            tool_router: Self::tool_router(),
        }
    }

    fn resolve(&self, tool: &str, external: bool) -> Option<PathBuf> {
        let exe = format!("{tool}{}", std::env::consts::EXE_SUFFIX);
        if external {
            return match self.cfg.tool_paths.get(tool) {
                Some(p) => Some(p.clone()).filter(|p| p.is_file()),
                None => find_on_path(&exe),
            };
        }
        match &self.cfg.bin_dir {
            Some(d) => Some(d.join(&exe)).filter(|p| p.is_file()),
            None => find_on_path(&exe),
        }
    }

    /// `program --version` (or what [`x::version_probe`] says for the tool), or None when it
    /// fails or prints nothing.
    async fn version(&self, tool: &str, program: &Path) -> Option<String> {
        if let Some(v) = self.state.lock().unwrap().versions.get(program) {
            return v.clone();
        }
        // medaka_consensus has no --version of its own; `medaka` in the same folder reports it.
        let asked = match program.file_name() {
            Some(n) if n == "medaka_consensus" => program.with_file_name("medaka"),
            _ => program.to_path_buf(),
        };
        let (arg, on_stderr) = x::version_probe(tool);
        let out = tokio::process::Command::new(&asked).arg(arg).stdin(std::process::Stdio::null()).output().await;
        let v = version_text(out.ok().map(|mut o| {
            if on_stderr {
                o.stdout = std::mem::take(&mut o.stderr);
            }
            o
        }));
        self.state.lock().unwrap().versions.insert(program.to_path_buf(), v.clone());
        v
    }

    fn save(&self, rec: CallRecord) {
        let mut st = self.state.lock().unwrap();
        if let Err(e) = st.run.add(rec) {
            // A record that can't be written must not go unnoticed, but the tool did run.
            eprintln!("irit-mcp: could not write run record in {}: {e}", st.run.dir.display());
        }
    }

    async fn execute<T: Serialize>(&self, mcp_tool: &str, params: &T, inv: Check<Invocation>) -> Done {
        let id = {
            let mut st = self.state.lock().unwrap();
            st.next_id += 1;
            st.next_id - 1
        };
        let mut rec = CallRecord {
            id,
            mcp_tool: mcp_tool.to_string(),
            status: Status::Rejected,
            params: serde_json::to_value(params).unwrap_or(Value::Null),
            program: None,
            argv: Vec::new(),
            version: None,
            cwd: self.cfg.ctx.cwd.to_string_lossy().into_owned(),
            started: record::now(),
            ended: String::new(),
            exit_status: None,
            inputs: Vec::new(),
            outputs: Vec::new(),
            dirs: Vec::new(),
            links: Vec::new(),
            stdout: None,
            stdout_sha256: None,
            stderr: None,
            stdout_is_output: false,
            env: Default::default(),
            external: false,
            error: None,
            assembly: None,
            warnings: Vec::new(),
            stdout_to: None,
            database: None,
            links_after: Vec::new(),
            concat: Vec::new(),
        };
        let finish = |mut rec: CallRecord, stdout: Vec<u8>, stderr: String| {
            rec.ended = record::now();
            self.save(rec.clone());
            Done { record: rec, stdout, stderr }
        };

        let inv = match inv {
            Ok(inv) => inv,
            Err(Invalid { field, message }) => {
                rec.error = Some(format!("{field}: {message}"));
                return finish(rec, Vec::new(), String::new());
            }
        };
        rec.argv = std::iter::once(inv.tool.to_string()).chain(inv.args.iter().cloned()).collect();
        rec.stdout_is_output = inv.stdout_is_output;
        rec.env = inv.env.clone();
        rec.external = inv.external;
        rec.warnings = inv.warnings.clone();
        rec.stdout_to = inv.stdout_to.as_ref().map(|p| p.to_string_lossy().into_owned());
        rec.database = inv.database.clone();
        let Some(program) = self.resolve(inv.tool, inv.external) else {
            rec.status = Status::Error;
            rec.error = Some(match (&self.cfg.bin_dir, self.cfg.tool_paths.get(inv.tool)) {
                (_, Some(p)) if inv.external => format!("{} not found at {} (--tool-path)", inv.tool, p.display()),
                _ if inv.external => x::install_hint(inv.tool),
                (Some(d), _) => format!("{} not found in {}", inv.tool, d.display()),
                (None, _) => format!("{} not found on PATH; install irit or start irit-mcp with --bin-dir", inv.tool),
            });
            return finish(rec, Vec::new(), String::new());
        };
        rec.program = Some(program.to_string_lossy().into_owned());
        rec.version = self.version(inv.tool, &program).await;
        // Recorded now and replaced when the call ends, so a call the client drops (or a server
        // stopped mid-call) still shows in run.json and replay.sh, as never finished.
        rec.status = Status::Started;
        self.save(rec.clone());

        let targets: Vec<PathBuf> = inv.outputs.iter().map(|p| validate::resolve(p)).collect();
        let _claim = self.busy.claim(id, targets).await;
        let dirs = validate::output_folders(&self.cfg.ctx, &inv.outputs);
        rec.dirs = dirs.iter().map(|d| d.to_string_lossy().into_owned()).collect();
        rec.links = inv
            .links
            .iter()
            .map(|(p, t)| record::LinkRecord { path: p.to_string_lossy().into_owned(), target: t.to_string_lossy().into_owned() })
            .collect();
        rec.concat = inv
            .concat
            .iter()
            .map(|(o, ins)| record::ConcatRecord {
                output: o.to_string_lossy().into_owned(),
                inputs: ins.iter().map(|i| i.to_string_lossy().into_owned()).collect(),
            })
            .collect();
        let links = inv.links.clone();
        let concat = inv.concat.clone();
        let (mut inputs, outputs) = (inv.inputs.clone(), inv.outputs.clone());
        let (bundled, prog, ctx) = (inv.bundled_data, program.clone(), self.cfg.ctx.clone());
        let (probe, args) = (inv.database_probe, inv.args.clone());
        let prepared = tokio::task::spawn_blocking(move || {
            for d in &dirs {
                std::fs::create_dir_all(d).map_err(|e| format!("could not create {}: {e}", d.display()))?;
            }
            // It may run the program (mlst --help), so off the async threads.
            let mut found = None;
            if let Some(bundled) = bundled {
                let data = bundled(&prog, &ctx);
                found = Some(data.len());
                inputs.extend(data);
            }
            let mut database = None;
            if let Some(probe) = probe {
                let (data, db) = probe(&prog, &ctx, &args);
                found = Some(data.len());
                inputs.extend(data);
                database = db;
            }
            let snap = record::snapshot(&outputs);
            // After the snapshot, so the links are recorded as outputs (and checked by replay.sh).
            for (link, target) in &links {
                make_link(link, target)?;
            }
            for (output, inputs) in &concat {
                record::concat_tables(output, inputs)?;
            }
            Ok::<_, String>((record::input_records(&inputs), snap, found, database))
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        let before = match prepared {
            Ok((input_recs, before, found, database)) => {
                rec.inputs = input_recs;
                if database.is_some() {
                    rec.database = database;
                } else if inv.database_probe.is_some() {
                    rec.warnings.push(format!("could not read which database version {} uses; the record doesn't say", inv.tool));
                }
                if found == Some(0) {
                    rec.warnings.push(format!(
                        "could not find the data {} brings with it, so the record doesn't hash it; its version is all that identifies it",
                        inv.tool
                    ));
                }
                before
            }
            Err(e) => {
                rec.status = Status::Error;
                rec.error = Some(e);
                return finish(rec, Vec::new(), String::new());
            }
        };

        let mut cmd = tokio::process::Command::new(&program);
        cmd.args(&inv.args).envs(&inv.env).current_dir(&self.cfg.ctx.cwd).stdin(std::process::Stdio::null()).kill_on_drop(true);
        // Bioconda's AMRFinderPlus warns without $CONDA_PREFIX (an environment used unactivated).
        // Not recorded in `env`: the prefix is this machine's, and the database is always passed
        // with --database, so the result doesn't depend on it.
        if inv.tool == "amrfinder"
            && std::env::var_os("CONDA_PREFIX").is_none()
            && let Some(prefix) = x::conda_prefix(&program)
        {
            cmd.env("CONDA_PREFIX", prefix);
        }
        let result = cmd.output().await;
        let out = match result {
            Ok(o) => o,
            Err(e) => {
                rec.status = Status::Error;
                rec.error = Some(format!("could not start {}: {e}", program.display()));
                return finish(rec, Vec::new(), String::new());
            }
        };
        // Before the outputs are recorded, so the file is one of them.
        let mut saved = Ok(());
        if let (true, Some(to)) = (out.status.success(), &inv.stdout_to) {
            saved = std::fs::write(to, &out.stdout).map_err(|e| format!("could not write {}: {e}", to.display()));
        }
        if let (true, Some((list, dir))) = (out.status.success(), &inv.link_listed) {
            match x::link_listed(&self.cfg.ctx.cwd, list, dir) {
                Ok(links) => rec.links_after = links,
                Err(e) => saved = Err(e),
            }
        }
        let outputs = inv.outputs.clone();
        rec.outputs = tokio::task::spawn_blocking(move || record::output_records(&before, &outputs)).await.unwrap_or_default();
        for o in &mut rec.outputs {
            o.volatile = inv.volatile.iter().any(|end| o.path.ends_with(end));
        }
        rec.warnings.extend(x::stderr_warnings(inv.tool, &String::from_utf8_lossy(&out.stderr)));
        rec.exit_status = out.status.code();
        let accepted = out.status.success() || inv.accept_exit.zip(out.status.code()).is_some_and(|(f, c)| f(c, &out.stdout));
        rec.status = if accepted { Status::Ok } else { Status::Failed };
        if let (true, Some(a)) = (out.status.success(), &inv.assembly) {
            rec.assembly = results::assembly_stats(a).ok().map(|v| record::AssemblyStats {
                path: a.to_string_lossy().into_owned(),
                contigs: v["contigs"].as_u64().unwrap_or(0),
                total_length: v["total_length"].as_u64().unwrap_or(0),
                n50: v["n50"].as_u64().unwrap_or(0),
            });
        }
        if out.status.success() {
            // Small files (a log, a table), read like the result summaries are.
            rec.warnings.extend(x::result_warnings(&inv));
            if inv.tool == "medaka_consensus"
                && let Some(model) = x::medaka_model_file(&String::from_utf8_lossy(&out.stderr)).filter(|m| m.is_file())
                && !rec.inputs.iter().any(|i| Path::new(&i.path) == model)
            {
                // About 1.5 MB: hashed here, after Medaka downloaded or found it.
                rec.inputs.extend(record::input_records(&[model]));
            }
        }
        if !accepted {
            rec.error = Some(match out.status.code() {
                Some(c) => format!("exit status {c}"),
                None => "killed by a signal".into(),
            });
        } else {
            // A zero exit without the files the tool always writes is not a result.
            let written = |p: &PathBuf| rec.outputs.iter().any(|o| Path::new(&o.path) == p);
            let missing: Vec<String> = inv
                .expect
                .iter()
                .filter(|group| !group.iter().any(written))
                .map(|g| g.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(" or "))
                .collect();
            if let Err(e) = saved {
                rec.status = Status::Error;
                rec.error = Some(e);
            } else if !missing.is_empty() {
                rec.status = Status::Failed;
                rec.error = Some(format!("exited 0 but did not write: {}", missing.join(", ")));
            }
        }

        let run_dir = {
            let st = self.state.lock().unwrap();
            let _ = st.run.ensure_dir();
            st.run.dir.clone()
        };
        let (so, se) = (format!("calls/{id:03}.stdout"), format!("calls/{id:03}.stderr"));
        if std::fs::write(run_dir.join(&so), &out.stdout).is_ok() {
            rec.stdout = Some(so);
        }
        if std::fs::write(run_dir.join(&se), &out.stderr).is_ok() {
            rec.stderr = Some(se);
        }
        rec.stdout_sha256 = Some(record::hash_bytes(&out.stdout));
        finish(rec, out.stdout, String::from_utf8_lossy(&out.stderr).into_owned())
    }

    /// Common envelope; `Err` carries an `isError` result for anything but a clean exit.
    // CallToolResult is rmcp's own error reply; these run once per tool call, so boxing it buys nothing.
    #[allow(clippy::result_large_err)]
    fn envelope(&self, d: &Done) -> Result<Value, CallToolResult> {
        let r = &d.record;
        let mut v = json!({"call_id": r.id, "run_id": self.cfg.run_id});
        if !r.argv.is_empty() {
            v["command"] = json!(r.argv.iter().map(|a| record::sh_quote(a)).collect::<Vec<_>>().join(" "));
        }
        match r.status {
            Status::Ok => {
                v["exit_status"] = json!(r.exit_status);
                v["outputs"] = json!(r.outputs);
                v["stderr"] = json!(tail(&d.stderr, STDERR_LIMIT));
                Ok(v)
            }
            Status::Rejected => {
                let (field, message) = r.error.as_deref().unwrap_or("").split_once(": ").unwrap_or(("", ""));
                v["error"] = json!("invalid_parameter");
                v["field"] = json!(field);
                v["message"] = json!(message);
                v["note"] = json!("nothing was run");
                Err(CallToolResult::structured_error(v))
            }
            // Started: never seen here, the call has ended by the time it is answered.
            Status::Error | Status::Started => {
                v["error"] = json!("tool_unavailable");
                v["message"] = json!(r.error);
                Err(CallToolResult::structured_error(v))
            }
            Status::Failed => {
                if r.exit_status == Some(0) {
                    v["error"] = json!("missing_outputs");
                    v["message"] = json!(r.error);
                } else {
                    v["error"] = json!("tool_failed");
                }
                v["exit_status"] = json!(r.exit_status);
                v["stderr"] = json!(tail(&d.stderr, STDERR_LIMIT));
                v["stdout"] = json!(tail(&d.stdout_text(), STDERR_LIMIT));
                if let Some(h) = x::failure_hint(r.argv.first().map(String::as_str).unwrap_or(""), r.exit_status, &d.stderr) {
                    v["hint"] = json!(h);
                }
                v["note"] = json!("the tool refused or failed; its outputs must not be used");
                Err(CallToolResult::structured_error(v))
            }
        }
    }

    fn reply(&self, d: Done, add: impl FnOnce(&Done, &mut Value)) -> Result<CallToolResult, ErrorData> {
        Ok(match self.envelope(&d) {
            Ok(mut v) => {
                add(&d, &mut v);
                CallToolResult::structured(v)
            }
            Err(e) => e,
        })
    }

    /// Where a call's stdout was saved in the run folder.
    fn stdout_file(&self, d: &Done) -> Option<PathBuf> {
        d.record.stdout.as_ref().map(|s| self.cfg.runs_root.join(&self.cfg.run_id).join(s))
    }

    /// The table a successful call produced: its output file, else its stdout.
    // CallToolResult is rmcp's own error reply; these run once per tool call, so boxing it buys nothing.
    #[allow(clippy::result_large_err)]
    fn table_text(&self, d: &Done, output: &Option<String>) -> Result<String, CallToolResult> {
        match output {
            Some(o) => std::fs::read_to_string(self.cfg.ctx.cwd.join(o)).map_err(|e| {
                CallToolResult::structured_error(json!({
                    "call_id": d.record.id,
                    "run_id": self.cfg.run_id,
                    "error": "output_unreadable",
                    "exit_status": d.record.exit_status,
                    "message": format!("the tool exited 0 but {o} could not be read: {e}"),
                    "note": "do not report this as an empty result",
                }))
            }),
            None => Ok(d.stdout_text()),
        }
    }

    /// Result of a third-party tool: the envelope, the version check, and `summarize`'s fields.
    /// A summary that can't be read from outputs the tool did write is an error, not an empty result.
    fn external_reply(&self, d: Done, summarize: impl FnOnce(&mut Value) -> Result<(), String>) -> Result<CallToolResult, ErrorData> {
        let mut v = match self.envelope(&d) {
            Ok(v) => v,
            Err(e) => return Ok(e),
        };
        let r = &d.record;
        let tool = r.argv.first().map(String::as_str).unwrap_or("");
        v["version"] = json!(r.version);
        if let Some(p) = x::pinned(tool) {
            v["checked_against"] = json!(format!("{tool} {}", p.version));
        }
        let mut warnings = r.warnings.clone();
        warnings.extend(x::version_warning(tool, r.version.as_deref()));
        v["warnings"] = json!(warnings);
        if let Err(e) = summarize(&mut v) {
            v["error"] = json!("output_unreadable");
            v["message"] = json!(format!("{tool} exited 0 but its output could not be read: {e}"));
            v["note"] = json!("do not report this as an empty result");
            return Ok(CallToolResult::structured_error(v));
        }
        Ok(CallToolResult::structured(v))
    }

    /// A warning when GTDB-Tk's data folder is neither in a dblock store (whose files dblock_verify
    /// checks) nor written by an earlier call of this run (whose outputs are hashed): then nothing
    /// in the record says what the folder held beyond its metadata.txt (and its skani database,
    /// when that is small enough to hash).
    fn unrecorded_data_warning(&self, data: &Path, skani_hashed: bool) -> Option<String> {
        let ctx = &self.cfg.ctx;
        let data = validate::resolve(data);
        let mut stores: Vec<PathBuf> = p::default_store(ctx).into_iter().collect();
        if let Ok(lock) = std::fs::read_to_string(ctx.cwd.join("dblock.lock")) {
            stores.extend(lock.lines().filter_map(|l| l.trim().strip_prefix("path = ")).map(|v| PathBuf::from(v.trim_matches('"'))));
        }
        if stores.iter().any(|s| data.starts_with(validate::resolve(s))) {
            return None;
        }
        let st = self.state.lock().unwrap();
        let produced = st.run.log.calls.iter().filter(|c| c.status == Status::Ok).flat_map(|c| &c.outputs).any(|o| {
            let o = Path::new(&o.path);
            o.starts_with(&data) || o.parent().is_some_and(|p| validate::resolve(p).starts_with(&data))
        });
        if produced {
            return None;
        }
        Some(format!(
            "data_path {} is not in a dblock store and no earlier call of this run wrote it, so the record holds only its \
             metadata.txt{}; replay.sh will use whatever the folder holds then. Fetch the data with dblock_fetch, or build it \
             with gtdbprep_ani in this run",
            data.display(),
            if skani_hashed { " and its skani database" } else { "" }
        ))
    }

    /// The successful call that wrote `path` as it is now (same path and SHA-256): in this run,
    /// else in another run under the runs folder, newest run id first.
    fn producer_of(&self, path: &Path) -> Option<CallRecord> {
        let want = validate::resolve(path);
        let (_, hash) = record::hash_file(path).ok()?;
        let wrote = |c: &CallRecord| {
            c.status == Status::Ok
                && c.outputs.iter().any(|o| o.sha256.as_deref() == Some(hash.as_str()) && validate::resolve(Path::new(&o.path)) == want)
        };
        let current = {
            let st = self.state.lock().unwrap();
            if let Some(c) = st.run.log.calls.iter().rev().find(|c| wrote(c)) {
                return Some(c.clone());
            }
            st.run.log.run_id.clone()
        };
        let mut runs: Vec<PathBuf> = std::fs::read_dir(&self.cfg.runs_root)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy() != current) && p.join("run.json").is_file())
            .collect();
        runs.sort();
        runs.iter().rev().find_map(|r| {
            let log: RunLog = serde_json::from_slice(&std::fs::read(r.join("run.json")).ok()?).ok()?;
            log.calls.into_iter().rev().find(|c| wrote(c))
        })
    }

    fn read_log(&self, run_id: Option<&str>) -> Result<RunLog, String> {
        let st = self.state.lock().unwrap();
        match run_id {
            None => Ok(st.run.log.clone()),
            Some(id) if id == st.run.log.run_id => Ok(st.run.log.clone()),
            Some(id) => {
                if id.is_empty() || id.starts_with('.') || id.contains(['/', '\\']) {
                    return Err(format!("{id:?} is not a run id"));
                }
                let path = self.cfg.runs_root.join(id).join("run.json");
                let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
            }
        }
    }
}

#[tool_router]
impl Irit {
    #[tool(description = "Build a pipeline sample sheet (CSV/TSV) from folders of FASTQ files. With `pipeline` or `schema` it uses that \
nf-core pipeline's own columns and validates every row against the pipeline's input schema, refusing values the pipeline would reject \
(the stderr then names the row, column and a hint such as `set` or `link_into`). exclude and exclude_from leave samples out (e.g. \
reads_verify's failed list). Returns the sheet's columns and rows.")]
    async fn sheetgen(&self, Parameters(params): Parameters<p::SheetgenParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("sheetgen", &params, p::sheetgen(&self.cfg.ctx, &params)).await;
        let text = if d.record.status == Status::Ok {
            match self.table_text(&d, &params.output) {
                Ok(t) => t,
                Err(e) => return Ok(e),
            }
        } else {
            String::new()
        };
        let full = params.output.as_ref().map(|o| self.cfg.ctx.cwd.join(o)).or_else(|| self.stdout_file(&d));
        self.reply(d, |_, v| {
            v["full_tables"] = json!({"rows": full});
            let (header, rows) = results::parse_table(&text);
            v["output"] = json!(params.output);
            v["columns"] = json!(header);
            v["row_count"] = json!(rows.len());
            v["rows"] = json!(results::table_objects(&header, &rows[..rows.len().min(ROW_LIMIT)]));
            v["truncated"] = json!(rows.len() > ROW_LIMIT);
        })
    }

    #[tool(description = "Read quality control (FastQC-equivalent checks, FastQC thresholds) on FASTQ/FASTA files. Writes an HTML and JSON \
report per file plus leanqc_summary.tsv into `outdir`. Returns per-file verdict (pass/warn/fail), the failed and warned checks with \
details, reads, GC and Q30, and the report paths.")]
    async fn leanqc(&self, Parameters(params): Parameters<p::LeanqcParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("leanqc", &params, p::leanqc(&self.cfg.ctx, &params)).await;
        if d.record.status == Status::Ok && results::leanqc_reports(&d.record.outputs).is_empty() {
            let mut v = self.envelope(&d).unwrap_or_else(|_| json!({}));
            v["error"] = json!("no_reports");
            v["message"] = json!("leanqc exited 0 but no *_leanqc.json report was found (or changed) in outdir");
            v["note"] = json!("there is no QC result to report; check outdir and stderr");
            return Ok(CallToolResult::structured_error(v));
        }
        self.reply(d, |d, v| {
            let reports = results::leanqc_reports(&d.record.outputs);
            let count = |s: &str| reports.iter().filter(|r| r["verdict"] == s).count();
            v["summary"] = json!({"files": reports.len(), "pass": count("pass"), "warn": count("warn"), "fail": count("fail")});
            v["reports"] = json!(reports);
            if let Some(o) = d.record.outputs.iter().find(|o| o.path.ends_with("leanqc_summary.tsv")) {
                v["full_tables"] = json!({"reports": o.path});
            }
            v.as_object_mut().unwrap().remove("outputs"); // the reports already list the paths
        })
    }

    #[tool(description = "Plan a sequencing run before sequencing: bases and read pairs per isolate at a target coverage (padded by a \
barcode-imbalance margin), isolates per run, and, with samples, runs needed. Run output comes from the vendor's specification \
(Illumina) or reported typical yields (nanopore, marked as such), each with its source URL. Cost per isolate only when the user \
gave run_price: seqplan has no prices. Writes nothing.")]
    async fn seqplan(&self, Parameters(params): Parameters<p::SeqplanParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("seqplan", &params, p::seqplan(&self.cfg.ctx, &params)).await;
        self.reply(d, |d, v| v["plan"] = serde_json::from_str(&d.stdout_text()).unwrap_or(Value::Null))
    }

    #[tool(description = "Join QC, assembly and typing outputs (fastp, leanqc, QUAST, Shovill's contigs.fa, Flye's assembly.fasta, Medaka's consensus.fasta, BUSCO, CheckM2, GTDB-Tk, Kraken 2, \
CoverM genome, mlst, AMRFinderPlus, Kleborate) found under results folders into one graded row per sample; include the Shovill/Flye/Medaka outdirs' parent for QUAST-style \
assembly statistics (contigs >= 500 bp, N50, L50, N90, largest contig, GC, Ns per 100 kbp) and Shovill's depth estimate. Mapped depth (coverm_genome) is graded with min_depth and \
compared with Shovill's estimate. Status, worst first: conflict (files disagree), fail, incomplete (a required \
measurement is missing), warn, pass. Returns each sample's status, reasons and values, and counts per status. Thresholds are starting \
points, not a standard: say so when reporting grades. In mode mag with a sheet, rows are bins and the bin_sample column names each bin's \
sample; the mimag_rrna_trna column says MIMAG's rRNA and tRNA genes were not checked, so a high* grade is not full MIMAG high quality.")]
    async fn isotable(&self, Parameters(params): Parameters<p::IsotableParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("isotable", &params, p::isotable(&self.cfg.ctx, &params)).await;
        let text = if d.record.status == Status::Ok {
            match self.table_text(&d, &params.output) {
                Ok(t) => t,
                Err(e) => return Ok(e),
            }
        } else {
            String::new()
        };
        let full = params.output.as_ref().map(|o| self.cfg.ctx.cwd.join(o)).or_else(|| self.stdout_file(&d));
        self.reply(d, |_, v| {
            v["full_tables"] = json!({"samples": full});
            let t = results::isotable_rows(&text);
            v["counts"] = t["counts"].clone();
            v["columns"] = t["columns"].clone();
            v["samples"] = t["samples"].clone();
        })
    }

    #[tool(description = "QUAST-style statistics of assembly FASTA files (plain or gzip), computed by isotable: contigs, total length, \
largest contig, N50, L50, N90, L90, GC %, Ns per 100 kbp and contigs >= 1 kb, over contigs of min_contig bp or more (default 500, QUAST's \
default), plus contigs_all and length_all over every contig. Seconds; recorded and replayed like any call. Returns one object per assembly.")]
    async fn assembly_stats(&self, Parameters(params): Parameters<p::AssemblyStatsParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("assembly_stats", &params, p::assembly_stats(&self.cfg.ctx, &params)).await;
        match serde_json::from_str::<Value>(&d.stdout_text()) {
            Ok(list) => self.reply(d, |_, v| v["assemblies"] = list),
            Err(e) => {
                let mut v = match self.envelope(&d) {
                    Ok(v) => v,
                    Err(e) => return Ok(e),
                };
                v["error"] = json!("output_unreadable");
                v["message"] = json!(format!("isotable exited 0 but its JSON could not be read: {e}"));
                v["note"] = json!("do not report this as an empty result");
                Ok(CallToolResult::structured_error(v))
            }
        }
    }

    #[tool(description = "List the reference databases dblock can fetch (GTDB-Tk, CheckM2, SILVA, Kraken 2, Bakta, CARD, AMRFinderPlus) with download \
size, size on disk and licence notes. Read-only.")]
    async fn dblock_catalog(&self, Parameters(params): Parameters<p::DblockCatalogParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("dblock_catalog", &params, p::dblock_catalog(&self.cfg.ctx, &params)).await;
        self.reply(d, |d, v| v["databases"] = json!(results::catalog_rows(&d.stdout_text())))
    }

    #[tool(description = "Add catalog databases to the project's dblock.toml (creates it). Downloads nothing.")]
    async fn dblock_add(&self, Parameters(params): Parameters<p::DblockAddParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("dblock_add", &params, p::dblock_add(&self.cfg.ctx, &params)).await;
        self.reply(d, |d, v| v["stdout"] = json!(d.stdout_text()))
    }

    #[tool(description = "Show whether the project's databases fit on disk and how they would be fetched. Downloads nothing and doesn't \
change the project, but creates the (empty) store folder if it doesn't exist yet, to measure its free space. Run this and show \
the user the sizes before dblock_fetch.")]
    async fn dblock_plan(&self, Parameters(params): Parameters<p::DblockProject>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("dblock_plan", &params, p::dblock_simple(&self.cfg.ctx, "plan", &params)).await;
        self.reply(d, |d, v| v["plan"] = json!(d.stdout_text()))
    }

    #[tool(description = "Download, verify and unpack the project's databases and update dblock.lock. Can download tens of GB and take \
hours. Requires confirm: true, which you may only set after showing the user dblock_plan's output and getting their agreement.")]
    async fn dblock_fetch(&self, Parameters(params): Parameters<p::DblockFetchParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("dblock_fetch", &params, p::dblock_fetch(&self.cfg.ctx, &params)).await;
        self.reply(d, |d, v| v["stdout"] = json!(d.stdout_text()))
    }

    #[tool(description = "Check that the locked databases are still on disk unchanged: names and sizes (seconds), or every file's \
SHA-256 with deep: true (minutes to hours). Read-only.")]
    async fn dblock_verify(&self, Parameters(params): Parameters<p::DblockVerifyParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("dblock_verify", &params, p::dblock_verify(&self.cfg.ctx, &params)).await;
        self.reply(d, |d, v| v["report"] = json!(d.stdout_text()))
    }

    #[tool(description = "Check installed tool versions (GTDB-Tk, CheckM2, Bakta, ...) against the locked databases. Read-only.")]
    async fn dblock_check(&self, Parameters(params): Parameters<p::DblockProject>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("dblock_check", &params, p::dblock_simple(&self.cfg.ctx, "check", &params)).await;
        self.reply(d, |d, v| v["report"] = json!(d.stdout_text()))
    }

    #[tool(description = "Environment variables (GTDBTK_DATA_PATH, CHECKM2DB, BAKTA_DB, AMRFINDER_DB, ...) pointing at the locked databases, as a \
map and as shell export lines. Read-only. Needs a project: in a new folder call dblock_add first (dblock_plan then shows which \
databases the shared store already holds).")]
    async fn dblock_env(&self, Parameters(params): Parameters<p::DblockProject>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("dblock_env", &params, p::dblock_simple(&self.cfg.ctx, "env", &params)).await;
        self.reply(d, |d, v| {
            let text = d.stdout_text();
            v["env"] = json!(results::env_exports(&text));
            v["shell"] = json!(text);
        })
    }

    #[tool(description = "fastp 1.4.0: trim and filter Illumina reads (single or paired-end) and write a JSON and HTML report. \
Adapters are auto-detected unless set. Returns the report paths and fastp's totals: reads before and after filtering, bases, \
Q30 % and duplication % (read by isotable's own fastp parser). Name `json` `<sample>.fastp.json` so isotable can join it.")]
    async fn fastp(&self, Parameters(params): Parameters<x::FastpParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("fastp", &params, x::fastp(&self.cfg.ctx, &params)).await;
        let json_path = self.cfg.ctx.cwd.join(&params.json);
        self.external_reply(d, |v| {
            v["report"] = json!({"json": params.json, "html": x::fastp_html(&params)});
            v["summary"] = results::fastp_summary(&json_path)?;
            Ok(())
        })
    }

    #[tool(description = "Shovill 1.4.2: assemble a bacterial isolate from paired-end Illumina reads (SPAdes by default, or SKESA, \
MEGAHIT, Velvet). Writes `<outdir>/contigs.fa`; use one outdir per sample. Needs at least 8 GB RAM (`ram`) and can take tens of minutes; \
skesa with nocorr is fastest. Returns the assembly's contig count, total length, N50, longest contig and GC %. Shovill always names the \
file contigs.fa: give mlst a label and amrfinder an output named after the sample so isotable joins them.")]
    async fn shovill(&self, Parameters(params): Parameters<x::ShovillParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("shovill", &params, x::shovill(&self.cfg.ctx, &params)).await;
        let contigs = self.cfg.ctx.cwd.join(&params.outdir).join("contigs.fa");
        self.external_reply(d, |v| {
            v["contigs_file"] = json!(contigs);
            v["assembly"] = results::assembly_stats(&contigs)?;
            Ok(())
        })
    }

    #[tool(description = "Flye 2.9.6: assemble a bacterial isolate from long reads (ONT R10.4.1 hac/sup reads are read_type nano-hq, \
the default). Writes `<outdir>/assembly.fasta` plus `assembly_info.txt` (each contig's length, depth and whether it is circular); \
use one empty outdir per sample. A 5 Mb genome at 50-100x takes roughly 10-30 minutes and a few GB of RAM. Returns the assembly's \
contig count, total length, N50, longest contig and GC %, and per contig its depth and circularity. Flye recovers small plasmids \
less reliably than consensus assemblers: check plasmid-borne genes. Polish with medaka next for fewer small insertions/deletions. \
Deep data: asm_coverage only limits the first stage, and Flye's later stages use every read; a 5.7 Mb genome at 450x went over 8 GB, \
so subsample reads above about 150x with rasusa first (e.g. coverage 100). Small plasmids: default mode can miss one at low depth \
(meta mode found a 5 kb resistance plasmid default missed), and Flye may close a small plasmid as 2-3 copies in one circle; \
a warning names such contigs, whose genes are then counted more than once.")]
    async fn flye(&self, Parameters(params): Parameters<x::FlyeParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("flye", &params, x::flye(&self.cfg.ctx, &params)).await;
        let dir = self.cfg.ctx.cwd.join(&params.outdir);
        self.external_reply(d, |v| {
            v["assembly_file"] = json!(dir.join("assembly.fasta"));
            v["assembly"] = results::assembly_stats(&dir.join("assembly.fasta"))?;
            v["contigs"] = json!(results::flye_info(&dir.join("assembly_info.txt"))?);
            Ok(())
        })
    }

    #[tool(description = "Rasusa 5.1.0: randomly subsample reads to a target depth (coverage with genome_size), number of bases, \
number of reads or fraction. Long reads: one file; Illumina: read 1 and read 2, kept as pairs. Use it before Flye on deep long-read \
data (above about 150x) so the assembly fits in memory, or to test how results hold at lower depth. Seed 1 by default, so the same \
call keeps the same reads. Writes one output per input (`.gz` names give gzip). Minutes for a few GB. Returns the outputs.")]
    async fn rasusa(&self, Parameters(params): Parameters<x::RasusaParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("rasusa", &params, x::rasusa(&self.cfg.ctx, &params)).await;
        let outs: Vec<PathBuf> = params.outputs.iter().map(|o| self.cfg.ctx.cwd.join(o)).collect();
        self.external_reply(d, |v| {
            v["output_files"] = json!(outs);
            Ok(())
        })
    }

    #[tool(description = "MEGAHIT 1.2.9: assemble a metagenome (or a co-assembly) from Illumina reads, for binning into MAGs. Writes \
`<outdir>/final.contigs.fa`. Memory for graph building is capped by `memory_gb` (default 4 GB; MEGAHIT's own default of 90% of the \
machine's RAM ignores memory caps). Takes minutes to hours. Returns the contig count, total length, N50, longest contig and GC %. \
Next: coverm_contig (depth) and metabat2 (bins).")]
    async fn megahit(&self, Parameters(params): Parameters<x::MegahitParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("megahit", &params, x::megahit(&self.cfg.ctx, &params)).await;
        let contigs = self.cfg.ctx.cwd.join(&params.outdir).join("final.contigs.fa");
        self.external_reply(d, |v| {
            v["contigs_file"] = json!(contigs);
            v["assembly"] = results::assembly_stats(&contigs)?;
            Ok(())
        })
    }

    #[tool(description = "Medaka 2.2.2 (medaka_consensus): polish a long-read draft assembly (e.g. Flye's assembly.fasta) with the \
same reads. Writes `<outdir>/consensus.fasta`; outdir must be empty. Give `model` (e.g. r1041_e82_400bps_bacterial_methylation; \
`medaka tools list_models` lists them) unless the read headers name the basecalling model, which many archive downloads don't. \
Runs on the CPU here: expect tens of minutes for a 5 Mb genome. On 8 GB machines set batch_size 50 (4.8 GiB) or 25 (3.7 GiB); \
Medaka's default 100 peaked at 7.4 GiB, with the same consensus. \
Returns the polished assembly's contig count, total length, N50 and GC %, and the model file Medaka used (path and SHA-256, also in the \
run record: Medaka downloads named models at run time).")]
    async fn medaka(&self, Parameters(params): Parameters<x::MedakaParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("medaka", &params, x::medaka(&self.cfg.ctx, &params)).await;
        let consensus = self.cfg.ctx.cwd.join(&params.outdir).join("consensus.fasta");
        let model = d.record.inputs.iter().find(|i| x::is_medaka_model(&i.path)).map(|i| json!({"path": i.path, "sha256": i.sha256}));
        self.external_reply(d, |v| {
            v["model_file"] = json!(model);
            v["assembly_file"] = json!(consensus);
            v["assembly"] = results::assembly_stats(&consensus)?;
            Ok(())
        })
    }

    #[tool(description = "CoverM 0.8.0 contig: map each sample's paired reads to the contigs (strobealign by default) and write a \
per-contig coverage table. With methods [\"metabat\"] the table is the depth input of metabat2 (and, with one sample, of semibin2 with \
an environment); give one read pair per sample (more samples help binning). bam_cache_dir also keeps each sample's sorted BAM, the \
bams input of semibin2. Returns per sample the reads mapped and the percentage, from CoverM's log, and the BAM files.")]
    async fn coverm_contig(&self, Parameters(params): Parameters<x::CovermContigParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("coverm_contig", &params, x::coverm_contig(&self.cfg.ctx, &params)).await;
        let mapped = results::coverm_mapped(&d.stderr);
        let table = self.cfg.ctx.cwd.join(&params.output);
        let bams: Vec<String> = match &params.bam_cache_dir {
            Some(dir) => params.r1.iter().map(|r1| x::coverm_cached_bam(Path::new(dir), &params.reference, r1).to_string_lossy().into_owned()).collect(),
            None => Vec::new(),
        };
        self.external_reply(d, |v| {
            v["output"] = json!(params.output);
            v["contigs_with_coverage"] = json!(results::table_rows(&table)?);
            v["mapped"] = json!(mapped);
            if !bams.is_empty() {
                v["bams"] = json!(bams);
            }
            Ok(())
        })
    }

    #[tool(description = "CoverM 0.8.0 genome, for many genomes and samples: map each sample's paired reads to a set of genomes \
(e.g. galah's dereplicated representatives; give them all in one call) and write one table, a row per genome plus `unmapped`, with per \
sample (named after its read 1 file) the relative abundance (%), mean depth, covered fraction and read count. CoverM's relative abundance \
is the genome's share of the summed mean coverage times the fraction of the sample's reads that mapped, so it is a share of all reads and \
`unmapped` holds the rest. A genome covered under min_covered_fraction (default 0 here) is reported as 0. The table is what co-occurrence \
analysis of genomes across samples takes. Returns per sample the reads mapped, the unmapped percentage and how many genomes were detected.")]
    async fn coverm_abundance(&self, Parameters(params): Parameters<x::CovermAbundanceParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("coverm_abundance", &params, x::coverm_abundance(&self.cfg.ctx, &params)).await;
        let mapped = results::coverm_mapped(&d.stderr);
        let table = self.cfg.ctx.cwd.join(&params.output);
        self.external_reply(d, |v| {
            let mut s = results::coverm_abundance_summary(&table)?;
            for row in s["samples"].as_array_mut().into_iter().flatten() {
                if let Some(m) = mapped.iter().find(|m| m["sample"] == row["sample"]) {
                    row["reads_mapped"] = m["reads_mapped"].clone();
                    row["reads_total"] = m["reads_total"].clone();
                    row["percent_mapped"] = m["percent"].clone();
                }
            }
            v["output"] = json!(params.output);
            v["abundance"] = s;
            Ok(())
        })
    }

    #[tool(description = "SemiBin 2.6.0 (SemiBin2 single_easy_bin): bin one sample's metagenome contigs into genomes (MAGs) with a \
neural network. Either a pretrained model (`environment`: human_gut, dog_gut, cat_gut, mouse_gut, pig_gut, chicken_caecum, human_oral, \
ocean, soil, built_environment, wastewater, or global when none matches) with `depth` (coverm_contig's metabat table of this sample) or \
`bams` (one); or, without environment, a model trained on this sample (self-supervised) from `bams` (coverm_contig's bam_cache_dir, one \
per sample mapped to these contigs). Writes `<outdir>/output_bins/<tag>_<n>.fa`: run checkm2 on `<outdir>/output_bins` with extension \
fa. Seed 1 unless set. Give each sample its own tag when bins of several samples go to galah. \
With `multi` (SemiBin2 multi_easy_bin): `contigs` is semibin2_concatenate's concatenated.fa and `bams` every sample's reads mapped \
to it; a model is trained per sample, and the bins are in `<outdir>/samples/<sample>/output_bins/` and, all together with the sample \
in front of their names, in `<outdir>/bins` (one checkm2 call and galah on that folder). Returns each bin's contigs, length, N50 \
and GC %.")]
    async fn semibin2(&self, Parameters(params): Parameters<x::Semibin2Params>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("semibin2", &params, x::semibin2(&self.cfg.ctx, &params)).await;
        let outdir = self.cfg.ctx.cwd.join(&params.outdir);
        let tag = x::semibin2_tag(&params).to_string();
        let found: Vec<(Option<String>, PathBuf)> = if params.multi {
            x::semibin2_multi_bins(&outdir, &self.cfg.ctx.cwd.join(&params.contigs), &tag).into_iter().map(|(s, b)| (Some(s), b)).collect()
        } else {
            x::semibin2_bins(&outdir, &tag).into_iter().map(|b| (None, b)).collect()
        };
        self.external_reply(d, |v| {
            let mut bins = Vec::new();
            for (sample, b) in found {
                let mut s = results::assembly_stats(&b)?;
                s["bin"] = json!(b.file_stem().map(|n| n.to_string_lossy().into_owned()));
                if let Some(sample) = sample {
                    s["sample"] = json!(sample);
                }
                s["file"] = json!(b);
                bins.push(s);
            }
            v["bins_dir"] = json!(outdir.join(if params.multi { "bins" } else { "output_bins" }));
            v["bin_count"] = json!(bins.len());
            v["binned_length"] = json!(bins.iter().map(|b| b["total_length"].as_u64().unwrap_or(0)).sum::<u64>());
            v["bins"] = json!(bins);
            Ok(())
        })
    }

    #[tool(description = "SemiBin 2.6.0 (SemiBin2 concatenate_fasta): the first step of multi-sample binning. Joins the contigs of \
several samples (each sample's own assembly, e.g. MEGAHIT's final.contigs.fa) into `<outdir>/concatenated.fa`, each contig renamed \
`<sample>:<contig>` after the name given in `samples`. Next: coverm_contig with this file as reference, every sample's reads and \
bam_cache_dir, then semibin2 with multi, this file as contigs and those BAMs. Returns the contigs and length per sample.")]
    async fn semibin2_concatenate(&self, Parameters(params): Parameters<x::Semibin2ConcatenateParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("semibin2_concatenate", &params, x::semibin2_concatenate(&self.cfg.ctx, &params)).await;
        let out = self.cfg.ctx.cwd.join(&params.outdir).join("concatenated.fa");
        self.external_reply(d, |v| {
            v["concatenated"] = json!(out);
            v["samples"] = json!(results::concatenated_samples(&out));
            Ok(())
        })
    }

    #[tool(description = "sylph 1.0.0 profile: species-level profile of read sets (several samples per call, paired r1/r2 or \
single-end reads) against prebuilt sylph databases and/or genome FASTA files sketched on the fly, by k-mer containment, without \
assembly. Two uses: (a) against GTDB (dblock's sylph-gtdb-r232-c1000, 5.2 GB, or sylph-gtdb-r220-c1000, 2.8 GB), the sample's species \
with their abundances and ANI; (b) with the sample's MAGs (galah's representatives.txt as genome_list) and estimate_unknown, how much \
of each sample the MAGs account for (the sum of Sequence_abundance). Genome IDs only: GTDB lineages need sylph-tax (not wrapped). \
Writes the profile table (TSV) to `output`; sylph names samples after their read file, and the result maps them to sample_names. \
Memory: the whole database is loaded; GTDB R232 c1000 peaked at 4.9 GiB (sylph's README: about 15 GB for the 13 GB R220 c200 \
database). Seconds to minutes per sample. Returns per sample the genomes detected, the sum of Sequence_abundance, and the top 10 \
genomes with taxonomic and sequence abundance, adjusted ANI and coverage.")]
    async fn sylph_profile(&self, Parameters(params): Parameters<x::SylphProfileParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("sylph_profile", &params, x::sylph_profile(&self.cfg.ctx, &params)).await;
        let table = self.cfg.ctx.cwd.join(&params.output);
        let samples = x::sylph_samples(&params);
        let database = d.record.database.clone();
        self.external_reply(d, |v| {
            v["output"] = json!(params.output);
            if database.is_some() {
                v["database"] = json!(database);
            }
            v["samples"] = json!(results::sylph_summary(&table, &samples, 10)?);
            v["sequence_abundance_sum_means"] = json!(if params.estimate_unknown {
                "percent of the sample's reads the genomes given account for (estimate_unknown); the rest is unknown to them"
            } else {
                "about 100 whenever anything is detected: without estimate_unknown, Sequence_abundance is a share of the detected genomes only"
            });
            Ok(())
        })
    }

    #[tool(description = "galah 0.6.3 cluster: dereplicate genomes (e.g. the bins of several samples) at an ANI (default 95%, a \
species) with skani, keeping one representative per cluster. With `checkm2_report` (CheckM2 quality_report.tsv files, one or a list \
that together cover every genome) the best genome by quality_formula represents each cluster, and min_completeness / max_contamination \
leave genomes out. Genomes are named after their files, so bins of different samples need different names (metabat2 prefix, semibin2 tag). \
Writes `<outdir>/clusters.tsv`, `<outdir>/representatives.txt` (coverm_abundance's genome_list) and `<outdir>/representatives/`, a link \
to each representative genome (genome_dir for gtdbprep_ani and gtdbprep_place). Returns the clusters, their sizes and the genomes left out.")]
    async fn galah(&self, Parameters(params): Parameters<x::GalahParams>) -> Result<CallToolResult, ErrorData> {
        let inv = x::galah(&self.cfg.ctx, &params);
        // the genome files given or found in the folder (the CheckM2 report is an input too)
        let cwd = self.cfg.ctx.cwd.clone();
        let reports: Vec<PathBuf> = params.checkm2_report.iter().flat_map(|r| r.paths()).map(|r| cwd.join(r)).collect();
        let given: Vec<String> = inv
            .as_ref()
            .map(|i| {
                i.inputs
                    .iter()
                    .filter(|p| !reports.contains(p))
                    .map(|p| p.strip_prefix(&cwd).unwrap_or(p).to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        let d = self.execute("galah", &params, inv).await;
        let outdir = self.cfg.ctx.cwd.join(&params.outdir);
        self.external_reply(d, |v| {
            let clusters = results::galah_clusters(&outdir.join("clusters.tsv"))?;
            let members: Vec<&str> = clusters.iter().flat_map(|c| c["members"].as_array().into_iter().flatten().filter_map(Value::as_str)).collect();
            let left_out: Vec<&String> = given.iter().filter(|g| !members.iter().any(|m| m.trim_start_matches("./") == g.as_str())).collect();
            v["genomes_given"] = json!(given.len());
            v["cluster_count"] = json!(clusters.len());
            v["left_out"] = json!(left_out);
            v["representatives_list"] = json!(outdir.join("representatives.txt"));
            v["representatives_dir"] = json!(outdir.join("representatives"));
            v["clusters"] = json!(clusters);
            // left_out is in no file galah writes: the genomes the call read that clusters.tsv lacks
            let left_out_from = format!(
                "the genomes in this call's inputs (describe_run with call_id {}) that {} does not list",
                v["call_id"],
                outdir.join("clusters.tsv").display()
            );
            v["full_tables"] = json!({"clusters": outdir.join("clusters.tsv"), "left_out": left_out_from});
            Ok(())
        })
    }

    #[tool(description = "CoverM 0.8.0 genome: depth of an isolate by read mapping. Maps the isolate's paired reads to its own \
assembly (strobealign by default; all contigs are one genome) and writes `output` (name it `<sample>.coverm.tsv` for isotable). Returns \
the mean depth (CoverM's mean, which leaves out 75 bp at each contig end) and the percentage of the assembly covered, and the reads \
mapped. Shovill's own depth figure is read bases over its genome-size estimate and can be 3x off without gsize: when the assembly has \
a shovill.log beside it, a warning says if the two differ by more than 1.5x. About half a minute for a 5.5 Mb genome at 50x.")]
    async fn coverm_genome(&self, Parameters(params): Parameters<x::CovermGenomeParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("coverm_genome", &params, x::coverm_genome(&self.cfg.ctx, &params)).await;
        let mapped = results::coverm_mapped(&d.stderr);
        let table = self.cfg.ctx.cwd.join(&params.output);
        self.external_reply(d, |v| {
            v["output"] = json!(params.output);
            v["genomes"] = json!(results::coverm_genome_summary(&table)?);
            v["mapped"] = json!(mapped);
            Ok(())
        })
    }

    #[tool(description = "Kleborate 3.2.4: typing of Klebsiella (and Escherichia) assemblies. The default kpsc preset (K. pneumoniae \
species complex) gives the species, MLST ST, virulence loci (yersiniabactin ybt, colibactin clb, aerobactin iuc, salmochelin iro, \
rmpADC, rmpA2) with virulence and resistance scores, acquired resistance genes and mutations, and K/O loci (Kaptive). Needs mash and \
minimap2 on PATH. Name the assemblies after the samples (shovill's link_as, e.g. genomes/s1.fna): Kleborate names rows after the file. \
Kleborate writes each assembly to the table of its species (`<outdir>/klebsiella_pneumo_complex_output.txt` for the KpSC; isotable reads \
these tables) and skips assemblies of species it doesn't type: warnings name those, and species outside the KpSC under the kpsc preset \
(typing `Not Tested`). Kleborate's bundled databases are hashed into the record. About half a minute per assembly.")]
    async fn kleborate(&self, Parameters(params): Parameters<x::KleborateParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("kleborate", &params, x::kleborate(&self.cfg.ctx, &params)).await;
        let data_files = d.record.inputs.iter().filter(|i| i.path.contains("/site-packages/")).count();
        // only the tables this call wrote
        let written: Vec<PathBuf> = d.record.outputs.iter().map(|o| PathBuf::from(&o.path)).collect();
        let tables = x::kleborate_tables(&written);
        self.external_reply(d, |v| {
            let mut rows = Vec::new();
            for t in &tables {
                for mut r in results::kleborate_summary(t)? {
                    r["table"] = json!(t.file_name().map(|n| n.to_string_lossy().into_owned()));
                    rows.push(r);
                }
            }
            v["tables"] = json!(tables);
            v["bundled_data_files_hashed"] = json!(data_files);
            v["assemblies"] = json!(rows);
            Ok(())
        })
    }

    #[tool(description = "MetaBAT 2.18: bin metagenome contigs into genomes (MAGs) by depth and tetranucleotide frequency. Give the \
assembly and coverm_contig's metabat depth table. Writes `<outdir>/<prefix>.<n>.fa` (prefix bin): run checkm2 on outdir with \
extension fa for completeness/contamination, then gtdbprep_ani / gtdbtk_classify_wf, then isotable mode mag for MIMAG tiers. Seed 1 \
unless set, so bins repeat. Returns each bin's contigs, length, N50 and GC %.")]
    async fn metabat2(&self, Parameters(params): Parameters<x::Metabat2Params>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("metabat2", &params, x::metabat2(&self.cfg.ctx, &params)).await;
        let outdir = self.cfg.ctx.cwd.join(&params.outdir);
        let prefix = x::metabat2_prefix(&params).to_string();
        self.external_reply(d, |v| {
            let mut bins = Vec::new();
            for b in x::metabat2_bins(&outdir, &prefix) {
                let mut s = results::assembly_stats(&b)?;
                s["bin"] = json!(b.file_stem().map(|n| n.to_string_lossy().into_owned()));
                s["file"] = json!(b);
                bins.push(s);
            }
            v["bin_count"] = json!(bins.len());
            v["binned_length"] = json!(bins.iter().map(|b| b["total_length"].as_u64().unwrap_or(0)).sum::<u64>());
            v["bins"] = json!(bins);
            Ok(())
        })
    }

    #[tool(description = "mlst 2.35.0: multi-locus sequence type of assemblies (FASTA) from the PubMLST schemes bundled with mlst, \
scheme detected unless `scheme` is set. Writes a tab-separated table to `outfile` (name it `<sample>.mlst.tsv`; with one assembly the \
sample part is used as the row's label, which isotable joins on). The bundled data's VERSION.txt, scheme map, BLAST database and \
profile tables (or those under $MLST_DBDIR) are hashed into the record. Returns per assembly: scheme, ST (`-` when no scheme matched, \
`~`/`?` marks novel or partial alleles) and alleles, plus `database_version`.")]
    async fn mlst(&self, Parameters(params): Parameters<x::MlstParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("mlst", &params, x::mlst(&self.cfg.ctx, &params)).await;
        let table = self.cfg.ctx.cwd.join(&params.outfile);
        let db_version = d
            .record
            .inputs
            .iter()
            .find(|i| i.path.ends_with("/VERSION.txt"))
            .and_then(|i| std::fs::read_to_string(&i.path).ok())
            .map(|t| t.trim().to_string());
        self.external_reply(d, |v| {
            v["database_version"] = json!(db_version);
            v["results"] = json!(results::mlst_summary(&table)?);
            v["outfile"] = json!(params.outfile);
            Ok(())
        })
    }

    #[tool(description = "AMRFinderPlus 4.2.7 (amrfinder): antimicrobial resistance genes and point mutations in an assembly \
(`nucleotide`) and/or proteins (`protein`, with `gff` when both). Needs an indexed AMRFinderPlus database (`database`, or $AMRFINDER_DB; \
dblock's amrfinderplus-db-4.2-2026-10-29.1 is fetched and indexed by dblock); its version, format and indexes are checked first. Set \
`organism` (e.g. Staphylococcus_aureus, Escherichia) for point mutations; `plus` adds virulence and stress genes. Writes `output` \
(name it `<sample>.amrfinder.tsv` for isotable). Returns the hits (gene, type, class, method, coverage, identity), counts per type and \
the AMR gene list isotable reads.")]
    async fn amrfinder(&self, Parameters(params): Parameters<x::AmrfinderParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("amrfinder", &params, x::amrfinder(&self.cfg.ctx, &params)).await;
        let report = self.cfg.ctx.cwd.join(&params.output);
        let db_version = d
            .record
            .inputs
            .iter()
            .find(|i| i.path.ends_with("version.txt"))
            .and_then(|i| std::fs::read_to_string(&i.path).ok())
            .map(|t| t.trim().to_string());
        self.external_reply(d, |v| {
            v["database_version"] = json!(db_version);
            v["report"] = json!(params.output);
            v["summary"] = results::amrfinder_summary(&report)?;
            v["full_tables"] = json!({"summary.hits": report});
            Ok(())
        })
    }

    #[tool(description = "abricate 1.4.0: screen assemblies (FASTA) against one of the databases bundled with abricate: ncbi \
(default), card, resfinder, argannot, megares (resistance genes), vfdb, victors, ecoli_vf, upec_expec_vf (virulence genes), plasmidfinder \
(plasmid replicons), ecoh (E. coli O/H antigens), bacmet2 (biocide and metal resistance). One database per call. Name the assemblies after \
the samples (shovill's link_as, e.g. genomes/s1.fna): the FILE column, and later hamronize's input_file_name and isotable's sample, come \
from the file name, so contigs.fa and other fixed assembler names are refused. Writes abricate's table (its stdout) to `output`. The \
database's `abricate --list` row (date its BLAST index was built, sequence count) goes into the run record and the result, and its files \
are hashed. Next: hamronize with tool abricate. Seconds per assembly. Returns hits per gene (files, best identity and coverage, product, \
resistance) and genes per file.")]
    async fn abricate(&self, Parameters(params): Parameters<x::AbricateParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("abricate", &params, x::abricate(&self.cfg.ctx, &params)).await;
        let table = self.cfg.ctx.cwd.join(&params.output);
        let database = d.record.database.clone();
        self.external_reply(d, |v| {
            v["database"] = json!(database);
            v["output"] = json!(params.output);
            v["summary"] = results::abricate_summary(&table)?;
            Ok(())
        })
    }

    #[tool(description = "hAMRonization 1.3.1 (hamronize abricate / amrfinderplus): convert one abricate or AMRFinderPlus 4.x report \
into the hAMRonization TSV, one row per gene, the layout isotable and nf-core/funcscan read. hAMRonization needs the tool's version and \
the database version (and, for AMRFinderPlus, the sample as input_file_name): the server takes them from the irit-mcp call that wrote \
the report (found by its path and SHA-256 in this run or an earlier one), the sample from the report's name (`s1.amrfinder.tsv`); \
give them when the report came from elsewhere. hAMRonization leaves out AMRFinderPlus's virulence rows and INTERNAL_STOP hits. A report \
without hits gives an empty file. Name outputs `<sample>.<tool>.hamronized.tsv`. Then hamronize_summarize joins several. Returns the \
metadata used and where each value came from, and the genes per input file.")]
    async fn hamronize(&self, Parameters(params): Parameters<x::HamronizeParams>) -> Result<CallToolResult, ErrorData> {
        let report = self.cfg.ctx.cwd.join(&params.report);
        let producer = if report.is_file() { self.producer_of(&report) } else { None };
        let metadata = x::hamronize_metadata(&params, producer.as_ref()).ok().map(|(m, _)| m);
        let inv = x::hamronize(&self.cfg.ctx, &params, producer.as_ref());
        let d = self.execute("hamronize", &params, inv).await;
        let table = self.cfg.ctx.cwd.join(&params.output);
        self.external_reply(d, |v| {
            v["metadata"] = json!(metadata);
            if let Some(c) = &producer {
                v["report_written_by"] = json!({"mcp_tool": c.mcp_tool, "call_id": c.id, "started": c.started});
            }
            v["output"] = json!(params.output);
            v["summary"] = results::hamronized_summary(&table)?;
            Ok(())
        })
    }

    #[tool(description = "hAMRonization 1.3.1 (hamronize summarize): join hAMRonization tables from hamronize (any tools and \
samples; empty ones are fine) into one TSV, sorted by input file, tool and gene, duplicate rows dropped: what nf-core/funcscan calls \
hamronization_combined_report.tsv. isotable reads it by its header. Returns the genes per input file and which tool run (tool and \
database versions) reported each.")]
    async fn hamronize_summarize(&self, Parameters(params): Parameters<x::HamronizeSummarizeParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("hamronize_summarize", &params, x::hamronize_summarize(&self.cfg.ctx, &params)).await;
        let table = self.cfg.ctx.cwd.join(&params.output);
        self.external_reply(d, |v| {
            v["output"] = json!(params.output);
            v["summary"] = results::hamronized_summary(&table)?;
            Ok(())
        })
    }

    #[tool(description = "Bakta 1.12.2: annotate a bacterial genome assembly (FASTA). Needs a Bakta v6 database (`db`, or $BAKTA_DB); \
its version.json and files are checked first. Writes GFF3, GenBank, EMBL, TSV, JSON and FASTA files named `<prefix>.*` into \
`outdir`. Takes minutes to an hour. Returns the counts from Bakta's summary (<prefix>.txt): sequence stats and features (CDSs, \
tRNAs, rRNAs, hypotheticals, ...).")]
    async fn bakta(&self, Parameters(params): Parameters<x::BaktaParams>) -> Result<CallToolResult, ErrorData> {
        let inv = x::bakta(&self.cfg.ctx, &params);
        let txt = inv.as_ref().ok().and_then(|i| i.expect.first()?.first().cloned());
        let d = self.execute("bakta", &params, inv).await;
        self.external_reply(d, |v| {
            let txt = txt.ok_or("no summary path")?;
            let text = std::fs::read_to_string(&txt).map_err(|e| format!("{}: {e}", txt.display()))?;
            v["summary_file"] = json!(txt);
            v["summary"] = results::bakta_summary(&text);
            Ok(())
        })
    }

    #[tool(description = "CheckM2 1.1.0 predict: completeness and contamination of genomes or MAGs (FASTA). Needs the CheckM2 \
DIAMOND database (`db`, or $CHECKM2DB). Set lowmem on 8-16 GB machines. With overwrite: true, CheckM2 empties `outdir` first. \
Returns per genome: completeness and contamination (%), read from quality_report.tsv by isotable's parser.")]
    async fn checkm2(&self, Parameters(params): Parameters<x::Checkm2Params>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("checkm2", &params, x::checkm2(&self.cfg.ctx, &params)).await;
        let report = self.cfg.ctx.cwd.join(&params.outdir).join("quality_report.tsv");
        self.external_reply(d, |v| {
            v["genomes"] = json!(results::checkm2_summary(&report)?);
            v["report"] = json!(report);
            Ok(())
        })
    }

    #[tool(description = "GTDB-Tk 2.8.0 classify_wf: GTDB taxonomy for the genomes in a folder (skani ANI screen, then tree placement \
for genomes without a species match). Needs the full GTDB-Tk reference data (`data_path`, or $GTDBTK_DATA_PATH), including skani/. \
Placement can need over 100 GB of RAM; on a laptop set pplacer_cpus 1 and scratch_dir. GTDB-Tk 2.8.0 has no option to skip the ANI \
screen and no memory cap of its own. Returns per genome: classification, method, closest reference and ANI, and warnings, from \
classify/<prefix>.{bac120,ar53}.summary.tsv.")]
    async fn gtdbtk_classify_wf(&self, Parameters(params): Parameters<x::GtdbtkClassifyWfParams>) -> Result<CallToolResult, ErrorData> {
        let inv = x::gtdbtk_classify_wf(&self.cfg.ctx, &params).map(|mut i| {
            if let Some(d) = i.env.get("GTDBTK_DATA_PATH").map(PathBuf::from) {
                let skani_hashed = !x::small_skani_db(&d.join("skani")).is_empty();
                i.warnings.extend(self.unrecorded_data_warning(&d, skani_hashed));
            }
            i
        });
        let summaries = inv.as_ref().map(|i| i.expect.concat()).unwrap_or_default();
        let d = self.execute("gtdbtk_classify_wf", &params, inv).await;
        // Only the summaries this call wrote: a stale ar53 file from an earlier run is not a result.
        let written: Vec<PathBuf> =
            summaries.into_iter().filter(|s| d.record.outputs.iter().any(|o| Path::new(&o.path) == s)).collect();
        self.external_reply(d, |v| {
            let mut genomes = Vec::new();
            for s in &written {
                genomes.extend(results::gtdbtk_summary(s)?);
            }
            v["full_tables"] = json!({"genomes": written});
            v["summary_files"] = json!(written);
            v["genomes"] = json!(genomes);
            Ok(())
        })
    }

    #[tool(description = "gtdbprep ani (irit): GTDB-Tk 2.8's ANI species screen on a laptop, without the 85 GB skani database. \
Screens the genomes locally against a screen index (dblock gtdbtk-r232-ani-screen), fetches only the reference sketches needed into a \
per-user cache, and runs GTDB-Tk's own screen on them. Needs GTDB-Tk 2.8 and skani 0.3.1 (`env`, or $GTDBPREP_ENV) and the \
placement-lite data (`data_path`, or $GTDBTK_DATA_PATH). Missing sketches are only fetched with `source` set (network; `gtdb` reads \
GTDB's server: ask the user). Returns per genome: whether the screen assigned it, the species, reference, ANI and AF, and \
summary_files: GTDB-Tk's ANI summaries (user_genome, reference_taxonomy), which cooccur's taxonomy and isotable read. Afterwards \
`<work>/gtdbtk_data` is a full GTDB-Tk data folder: pass it as gtdbtk_classify_wf's data_path for GTDB-Tk's usual summary files \
(seconds for genomes the screen assigned).")]
    async fn gtdbprep_ani(&self, Parameters(params): Parameters<x::GtdbprepAniParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("gtdbprep_ani", &params, x::gtdbprep_ani(&self.cfg.ctx, &params)).await;
        let work = self.cfg.ctx.cwd.join(&params.work);
        let mut v = match self.envelope(&d) {
            Ok(v) => v,
            Err(e) => return Ok(e),
        };
        let stdout = d.stdout_text();
        v["stdout"] = json!(tail(&stdout, STDERR_LIMIT));
        v["warnings"] = json!(d.record.warnings);
        match results::gtdbprep_ani_summary(&stdout, &work) {
            Ok(g) => {
                v["genomes"] = json!(g);
                v["full_tables"] = json!({"genomes": [self.stdout_file(&d), work.join("out/classify/ani_screen")]});
            }
            Err(e) => {
                v["error"] = json!("output_unreadable");
                v["message"] = json!(format!("gtdbprep exited 0 but its result could not be read: {e}"));
                v["note"] = json!("do not report this as an empty result");
                return Ok(CallToolResult::structured_error(v));
            }
        }
        v["data_path_for_classify"] = json!(work.join("gtdbtk_data"));
        let summaries: Vec<PathBuf> = ["bac120", "ar53"]
            .iter()
            .map(|m| work.join(format!("out/classify/ani_screen/gtdbtk.{m}.ani_summary.tsv")))
            .filter(|p| p.is_file())
            .collect();
        v["summary_files"] = json!(summaries);
        Ok(CallToolResult::structured(v))
    }

    #[tool(description = "sheetgen verify (irit): check read files before analysis. Fully decompresses each gzip file (every member, \
CRC and length), checks the FASTQ records, computes MD5 and SHA-256, and compares them with expected MD5s from md5sum files (md5) or \
ENA (ena: network, ask the user first). Each file is ok, mismatch, corrupt (with the byte offset and record of the first problem) or \
\"not listed\" (no expected MD5 for it). Run it on downloaded reads before assembly: corrupt downloads can arrive without any download error. About 3-4 s per \
500 MB file. Returns the per-file report; the call is an error when any file has a problem, and `problems` names each bad file and why. \
With `failed`, the corrupt and mismatched files are also written to that file, one per line, for sheetgen's exclude_from.")]
    async fn reads_verify(&self, Parameters(params): Parameters<p::ReadsVerifyParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("reads_verify", &params, p::reads_verify(&self.cfg.ctx, &params)).await;
        let report: Option<Value> = serde_json::from_str(&d.stdout_text()).ok();
        let failed_list = params.failed.as_ref().map(|f| self.cfg.ctx.cwd.join(f));
        match (self.envelope(&d), report) {
            // sheetgen verify exits 1 with its report when a file has a problem: recorded as ok
            // (exit status 1, replayed as such), answered as an error naming the files
            (Ok(mut v), Some(r)) if d.record.exit_status == Some(1) => {
                v["error"] = json!("reads_have_problems");
                let problems = results::reads_problems(&r);
                let total = r["files"].as_array().map_or(0, Vec::len);
                let mut named: Vec<String> =
                    problems.iter().take(10).map(|p| format!("{} ({}: {})", p["path"].as_str().unwrap_or("?"), p["status"].as_str().unwrap_or("?"), p["why"].as_str().unwrap_or(""))).collect();
                if problems.len() > 10 {
                    named.push(format!("and {} more (see problems)", problems.len() - 10));
                }
                v["message"] = json!(format!("{} of {total} read files have problems: {}", problems.len(), named.join("; ")));
                v["problems"] = json!(problems);
                if let Some(f) = &failed_list {
                    v["failed_list"] = json!(f);
                    v["next"] = json!("give failed_list to sheetgen's exclude_from to leave those samples out of the sheet");
                }
                v["report"] = r;
                Ok(CallToolResult::structured_error(v))
            }
            (Ok(mut v), Some(r)) => {
                v["failed_list"] = json!(failed_list);
                v["report"] = r;
                Ok(CallToolResult::structured(v))
            }
            (Ok(mut v), None) => {
                v["error"] = json!("output_unreadable");
                v["message"] = json!("sheetgen verify exited 0 but its JSON report could not be read");
                v["note"] = json!("do not report the files as checked");
                Ok(CallToolResult::structured_error(v))
            }
            (Err(e), _) => Ok(e),
        }
    }

    #[tool(description = "cooccur (irit): which genomes rise and fall together across samples, from coverm_abundance's genome x sample \
table. Centred log-ratio, then proportionality rho (default) or Spearman, seeded permutation p-values and Benjamini-Hochberg q-values; \
with a GTDB-Tk taxonomy, Patescibacteria (CPR) are labelled and CPR-non-CPR pairs listed as host candidates. Needs at least 5 samples; \
strong pairs need about 10-20 samples and weaker ones 20-40 (docs/tools/cooccur.md). Association only: not proof of interaction. \
Seconds for hundreds of genomes. Returns the summary and the edge-list path.")]
    async fn cooccur(&self, Parameters(params): Parameters<p::CooccurParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("cooccur", &params, p::cooccur(&self.cfg.ctx, &params)).await;
        let summary_path = self.cfg.ctx.cwd.join(params.summary.clone().unwrap_or_else(|| format!("{}.summary.json", params.output.trim_end_matches(".tsv"))));
        let edges = self.cfg.ctx.cwd.join(&params.output);
        self.reply(d, |_, v| {
            v["edges_file"] = json!(edges);
            match std::fs::read_to_string(&summary_path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
                Some(s) => v["summary"] = s,
                None => v["summary_unreadable"] = json!(summary_path),
            }
        })
    }

    #[tool(description = "gtdbprep place (irit): GTDB tree placement on the laptop data (dblock gtdbtk-r232-placement-lite), for genomes \
gtdbprep_ani could not assign to a species. Runs GTDB-Tk 2.8.0 identify, align --skip_gtdb_refs and classify without the ANI screen, with \
gPlace as the placer under max_memory (6G kept every R232 tree at about 5 GiB), and checks that gPlace made every placement. Needs GTDB-Tk \
2.8.0 with gPlace (env or $GTDBPREP_ENV). Pass gtdbprep_ani's work folder as skip_assigned so assigned genomes keep the screen's call. \
Minutes per genome. Returns place.tsv's rows (genome, classification, method).")]
    async fn gtdbprep_place(&self, Parameters(params): Parameters<p::GtdbprepPlaceParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("gtdbprep_place", &params, p::gtdbprep_place(&self.cfg.ctx, &params)).await;
        let table = self.cfg.ctx.cwd.join(&params.work).join("place.tsv");
        self.reply(d, |_, v| {
            v["place_tsv"] = json!(table);
            if let Ok(text) = std::fs::read_to_string(&table) {
                let mut lines = text.lines();
                let head: Vec<&str> = lines.next().unwrap_or("").split('\t').collect();
                let rows: Vec<Value> = lines
                    .filter(|l| !l.is_empty())
                    .map(|l| {
                        let m: serde_json::Map<String, Value> = head.iter().zip(l.split('\t')).map(|(k, x)| (k.to_string(), json!(x))).collect();
                        Value::Object(m)
                    })
                    .collect();
                v["genomes"] = json!(rows);
                v["full_tables"] = json!({"genomes": table});
            }
        })
    }

    #[tool(description = "dock env (irit): build the tools dock needs — a uv virtualenv with pinned versions (RDKit, Meeko, pdb2pqr, \
ProLIF, MDAnalysis) and the AutoDock Vina binary, checked against a recorded SHA-256. Downloads about 1 GB the first time and takes \
minutes; afterwards it is a no-op. No conda. Pass check: true to report what is installed without downloading anything. Run this \
once before dock_run or dock_validate.")]
    async fn dock_env(&self, Parameters(params): Parameters<p::DockEnvParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("dock_env", &params, p::dock_env(&self.cfg.ctx, &params)).await;
        self.reply(d, |d, v| v["environment"] = json!(d.stdout_text()))
    }

    #[tool(description = "dock validate (irit): the control for a docking method. Redocks a ligand whose crystal pose is already \
solved (give the PDB entry, the ligand's three-letter code and its SMILES) and reports the symmetry-corrected RMSD between the \
top-ranked pose and the crystal pose. At or under 2 A the method reproduced a pose it can be checked against; over 2 A the setup is \
wrong (box, protonation, a missing cofactor) and its scores on novel compounds mean nothing. Run this on the target before \
dock_run, and report the RMSD alongside any docking result. Minutes. Needs dock_env.")]
    async fn dock_validate(&self, Parameters(params): Parameters<p::DockValidateParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("dock_validate", &params, p::dock_validate(&self.cfg.ctx, &params)).await;
        let out = self.cfg.ctx.cwd.join(&params.out);
        self.reply(d, |_, v| {
            dock_results(&out, v);
            let rmsd = v["results"]["rmsd_to_reference"].as_array().and_then(|a| a.first()).and_then(|x| x.as_f64());
            if let Some(r) = rmsd {
                v["redock_rmsd"] = json!(r);
                v["redock_passed"] = json!(r <= 2.0);
                v["interpretation"] = json!(if r <= 2.0 {
                    format!("the top-ranked pose is {r:.2} A from the crystal pose: the method reproduced a known answer on this target")
                } else {
                    format!("the top-ranked pose is {r:.2} A from the crystal pose, over the 2 A a redock is normally expected to reach. \
Do not dock novel compounds against this setup until it reproduces the known pose: check the box, the protonation and whether the \
pocket needs a cofactor or metal that dock removed.")
                });
            }
        })
    }

    #[tool(description = "dock run (irit): dock a ligand (SMILES, or a file with 3D coordinates) into a receptor with AutoDock Vina. \
The box comes from center [x,y,z] (with size, default 24 A cubed) or from reference, a bound ligand the box is drawn around. Waters, \
metals, cofactors and other ligands are removed and one chain is kept. Writes report.html (self-contained, no network), results.json \
and manifest.json (tool versions, every command, box, seed, thread count, output hashes). Minutes. Needs dock_env, and dock_validate \
on the same target first. Reporting rules: the affinity is a Vina score in kcal/mol, NOT a binding free energy and not a Kd — never \
convert it to one; report every pose returned, not only the best, since poses within ~1 kcal/mol that sit over 5 A apart mean the \
search did not settle on one binding mode; and a score without a passing redock RMSD for the target is not evidence.")]
    async fn dock_run(&self, Parameters(params): Parameters<p::DockRunParams>) -> Result<CallToolResult, ErrorData> {
        let d = self.execute("dock_run", &params, p::dock_run(&self.cfg.ctx, &params)).await;
        let out = self.cfg.ctx.cwd.join(&params.out);
        self.reply(d, |_, v| {
            dock_results(&out, v);
            v["affinity_note"] = json!("Vina score in kcal/mol, not a binding free energy and not a Kd.");
            if let Some(poses) = v["results"]["poses"].as_array() {
                let spread = poses.iter().filter(|p| p["rmsd_ub"].as_f64().is_some_and(|x| x > 5.0)).count();
                if spread > 0 {
                    v["pose_spread"] = json!(format!(
                        "{spread} of {} poses sit more than 5 A from the top one — a different part of the pocket, or the molecule \
flipped end to end, not variations on one binding mode. Say so when reporting the top score.",
                        poses.len()
                    ));
                }
            }
        })
    }

    #[tool(description = "Show a run record: by default a summary of every call (tool, status, version, error, warnings, \
output paths); with detail, every call's exact command, working directory, input and output files with SHA-256, times \
and exit status; with call_id, that one call in full. Also the paths of replay.sh (re-runs the commands without an AI) \
and the RO-Crate.")]
    async fn describe_run(&self, Parameters(params): Parameters<p::DescribeRunParams>) -> Result<CallToolResult, ErrorData> {
        match self.read_log(params.run_id.as_deref()) {
            Ok(log) => {
                let dir = self.cfg.runs_root.join(&log.run_id);
                let mut v = json!({
                    "run_dir": dir,
                    "replay_script": dir.join("replay.sh"),
                    "ro_crate": dir.join("ro-crate-metadata.json"),
                    "current": log.run_id == self.cfg.run_id,
                });
                if let Some(id) = params.call_id {
                    let Some(call) = log.calls.iter().find(|c| c.id == id) else {
                        return Ok(CallToolResult::structured_error(json!({
                            "error": "call_not_found",
                            "message": format!("run {} has no call {id} (it has {})", log.run_id, log.calls.len()),
                        })));
                    };
                    v["run_id"] = json!(log.run_id);
                    v["call"] = json!(call);
                    let run_json = dir.join("run.json");
                    v["full_tables"] = json!({"call.inputs": run_json, "call.outputs": run_json});
                } else if params.detail {
                    v["run"] = json!(log);
                    v["full_tables"] = json!({"run.calls": dir.join("run.json")});
                    v["keep_last"] = json!(["run.calls"]); // the newest calls, when shortened
                } else {
                    v["run"] = json!({
                        "run_id": log.run_id,
                        "created": log.created,
                        "irit_mcp_version": log.irit_mcp_version,
                        "license": log.license,
                        "calls": log.calls.iter().map(record::call_summary).collect::<Vec<_>>(),
                    });
                    v["full_tables"] = json!({"run.calls": dir.join("run.json")});
                    v["keep_last"] = json!(["run.calls"]); // the newest calls, when shortened
                    v["note"] = json!("summary; pass detail: true for every call's full record, or call_id for one");
                }
                Ok(CallToolResult::structured(v))
            }
            Err(e) => Ok(CallToolResult::structured_error(json!({"error": "run_not_found", "message": e}))),
        }
    }

    #[tool(description = "List recorded runs (one per server session) with their number of calls by status (unfinished: calls that \
started but never ended, e.g. dropped by the client).")]
    async fn list_runs(&self, Parameters(_): Parameters<p::ListRunsParams>) -> Result<CallToolResult, ErrorData> {
        let mut runs = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&self.cfg.runs_root) {
            for e in rd.flatten() {
                let Ok(bytes) = std::fs::read(e.path().join("run.json")) else { continue };
                let Ok(log) = serde_json::from_slice::<RunLog>(&bytes) else { continue };
                let count = |s: Status| log.calls.iter().filter(|c| c.status == s).count();
                runs.push(json!({
                    "run_id": log.run_id,
                    "created": log.created,
                    "calls": log.calls.len(),
                    "ok": count(Status::Ok),
                    "failed": count(Status::Failed),
                    "rejected": count(Status::Rejected) + count(Status::Error),
                    "unfinished": count(Status::Started),
                    "tools": log.calls.iter().map(|c| c.mcp_tool.as_str()).collect::<std::collections::BTreeSet<_>>(),
                }));
            }
        }
        runs.sort_by(|a, b| b["created"].as_str().cmp(&a["created"].as_str()));
        Ok(CallToolResult::structured(json!({
            "runs_dir": self.cfg.runs_root,
            "current_run": self.cfg.run_id,
            "runs": runs,
        })))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Irit {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("irit-mcp", record::IRIT_MCP_VERSION))
            .with_instructions(INSTRUCTIONS)
    }

    // A tool such as CheckM2's DIAMOND step can run for an hour without printing anything. Clients
    // give up on a call that sends nothing for a while (Claude Code: 30 minutes without a response
    // or progress), so while a call runs, a progress notification goes out every minute
    // (`IRIT_MCP_PROGRESS_SECS`) when the client asked for them with a progress token.
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, ErrorData> {
        let ticker = context.meta.get_progress_token().map(|token| {
            let (peer, tool) = (context.peer.clone(), request.name.to_string());
            let every = progress_every();
            tokio::spawn(async move {
                let start = std::time::Instant::now();
                let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
                for n in 1u32.. {
                    tick.tick().await;
                    let minutes = start.elapsed().as_secs() / 60;
                    let note = rmcp::model::ProgressNotificationParam::new(token.clone(), f64::from(n))
                        .with_message(format!("{tool} still running ({minutes} min)"));
                    if peer.notify_progress(note).await.is_err() {
                        break;
                    }
                }
            })
        });
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        let result = self.tool_router.call(tcc).await;
        if let Some(t) = ticker {
            t.abort();
        }
        result.map(fit_response)
    }
}

/// Every tool result goes through [`results::fit_result`], so none is larger than MCP clients
/// accept.
fn fit_response(response: rmcp::model::CallToolResponse) -> rmcp::model::CallToolResponse {
    let rmcp::model::CallToolResponse::Complete(r) = response else { return response };
    let Some(mut v) = r.structured_content.clone() else { return rmcp::model::CallToolResponse::Complete(r) };
    if !results::fit_result(&mut v, result_chars()) {
        return rmcp::model::CallToolResponse::Complete(r);
    }
    let mut fitted = if r.is_error == Some(true) { CallToolResult::structured_error(v) } else { CallToolResult::structured(v) };
    fitted.result_type = r.result_type;
    fitted.meta = r.meta;
    rmcp::model::CallToolResponse::Complete(fitted)
}

/// Characters a tool result may have: `IRIT_MCP_RESULT_CHARS`, default [`results::RESULT_CHARS`].
fn result_chars() -> usize {
    std::env::var("IRIT_MCP_RESULT_CHARS").ok().and_then(|v| v.parse::<usize>().ok()).filter(|&n| n >= 1000).unwrap_or(results::RESULT_CHARS)
}

/// How often a running call sends a progress notification: `IRIT_MCP_PROGRESS_SECS` seconds,
/// default 60.
fn progress_every() -> std::time::Duration {
    let secs = std::env::var("IRIT_MCP_PROGRESS_SECS").ok().and_then(|v| v.parse::<u64>().ok()).filter(|&s| s > 0);
    std::time::Duration::from_secs(secs.unwrap_or(60))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn failed_version_is_none() {
        use std::os::unix::process::ExitStatusExt;
        let out = |code: i32, stdout: &str| std::process::Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        };
        assert_eq!(version_text(Some(out(0, "leanqc 0.1.0\n"))), Some("leanqc 0.1.0".into()));
        assert_eq!(version_text(Some(out(0, "  \n"))), None);
        assert_eq!(version_text(Some(out(2, "leanqc 0.1.0"))), None);
        assert_eq!(version_text(None), None);
    }

    #[test]
    fn overlapping_targets() {
        let p = |s: &str| PathBuf::from(s);
        assert!(overlaps(&[p("/w/qc")], &[p("/w/qc/a.json")]));
        assert!(overlaps(&[p("/w/qc/a.json")], &[p("/w/qc")]));
        assert!(overlaps(&[p("/w/a.csv")], &[p("/w/a.csv")]));
        assert!(!overlaps(&[p("/w/qc")], &[p("/w/qc2")]));
        assert!(!overlaps(&[], &[p("/w")]));
    }

    #[tokio::test]
    async fn overlapping_calls_wait_for_each_other() {
        let busy = Arc::new(Busy::default());
        let first = busy.claim(1, vec![PathBuf::from("/w/qc")]).await;
        // a different target is not held up
        drop(busy.claim(2, vec![PathBuf::from("/w/other")]).await);
        let b = busy.clone();
        let waiter = tokio::spawn(async move {
            let _c = b.claim(3, vec![PathBuf::from("/w/qc/x.json")]).await;
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished(), "overlapping call ran concurrently");
        drop(first);
        tokio::time::timeout(Duration::from_secs(5), waiter).await.unwrap().unwrap();
        assert!(busy.active.lock().unwrap().is_empty());
    }
}
