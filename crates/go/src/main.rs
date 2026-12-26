//! Travsr Phase B: Go semantic analysis.
//!
//! Runs `scip-go index --output {scratch}/index.scip ./...` (cwd = root) inside
//! the ADR-017 sandbox (Standard policy) and returns call/reference edges to the
//! Travsr daemon via the plugin protocol. In a `go.work` workspace each module
//! gets its own pattern: Go limits `./...` to the module it starts in.
//!
//! IMPORTANT: `./...` is required. Passing root as a positional arg causes scip-go
//! to load only `[1/1]` (root package), silently skipping all sub-packages. On a
//! large repo like Kubernetes (2255 packages) that means 0 edges.
//!
//! Install:  go install github.com/sourcegraph/scip-go/cmd/scip-go@latest
//! Register: travsr lang add go

use anyhow::Context as _;
use std::path::Path;
use travsr_core::Language;
use travsr_plugin_sdk::{
    run_plugin, InvokeRequest, InvokeResponse, ParseRequest, ParseResponse, Plugin,
};

/// Below the host's 900 s so a run that finishes late can still read its index
/// and answer. A host older than that limit stops the run at 300 s itself.
const TIMEOUT_SECS: u64 = 780;

struct GoPhaseB;

impl Plugin for GoPhaseB {
    fn language(&self) -> Language {
        Language::Go
    }
    fn extensions(&self) -> &[&str] {
        &["go"]
    }
    fn supports_phase_b(&self) -> bool {
        scip_go_available()
    }

    fn parse(&self, _req: &ParseRequest) -> ParseResponse {
        // Phase A (Tree-sitter structural parse) is handled by the built-in
        // Go plugin in the core daemon. This binary is Phase B only.
        ParseResponse::default()
    }

    fn invoke_phase_b(&self, req: &InvokeRequest) -> InvokeResponse {
        match run_scip_go(&req.root, req.corpus.as_str()) {
            Ok(resp) => resp,
            Err(e) => {
                tracing::warn!("scip-go failed for {}: {e}", req.root.display());
                InvokeResponse::default()
            }
        }
    }
}

static SCIP_GO_BIN: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();

fn find_scip_go() -> Option<&'static std::path::PathBuf> {
    SCIP_GO_BIN
        .get_or_init(|| {
            // 1. Try PATH first
            if std::process::Command::new("scip-go")
                .arg("--help")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok()
            {
                return Some(std::path::PathBuf::from("scip-go"));
            }
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from)?;
            // 2. travsr-managed install (manual placement in ~/.travsr/bin/)
            let candidate = home.join(".travsr/bin/scip-go");
            if candidate.exists() {
                return Some(candidate);
            }
            // 3. Default GOPATH: `go install ...` lands here when GOPATH is unset
            let candidate = home.join("go/bin/scip-go");
            candidate.exists().then_some(candidate)
        })
        .as_ref()
}

fn scip_go_available() -> bool {
    find_scip_go().is_some()
}

/// One `./<module>/...` pattern per workspace module under `root`: the `go.work`
/// modules, or just `./...` for a single module or when `go` cannot say.
fn package_patterns(root: &Path) -> Vec<String> {
    let listed = std::process::Command::new("go")
        .args(["list", "-m", "-f", "{{.Dir}}"])
        .current_dir(root)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    // Go prints resolved paths; `root` may go through a symlink.
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let root = real(root);
    let patterns: Vec<String> = listed
        .lines()
        .filter_map(|dir| {
            let dir = real(Path::new(dir));
            let rel = dir.strip_prefix(&root).ok()?;
            let rel = rel.to_string_lossy().replace('\\', "/");
            Some(if rel.is_empty() {
                "./...".to_string()
            } else {
                format!("./{rel}/...")
            })
        })
        .collect();
    if patterns.is_empty() {
        vec!["./...".to_string()]
    } else {
        patterns
    }
}

fn run_scip_go(root: &Path, corpus: &str) -> anyhow::Result<InvokeResponse> {
    let bin = find_scip_go().ok_or_else(|| {
        anyhow::anyhow!(
            "scip-go not found. Install with: go install github.com/scip-code/scip-go/cmd/scip-go@latest"
        )
    })?;

    // scip-go writes to a file (not stdout); use a temp dir as scratch space.
    let scratch = tempfile::tempdir().context("failed to create temp dir")?;
    let output_path = scratch.path().join("index.scip");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(TIMEOUT_SECS);

    let mut child = std::process::Command::new(bin)
        .arg("index")
        .arg("--output")
        .arg(&output_path)
        .args(package_patterns(root))
        .current_dir(root)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("failed to spawn scip-go")?;

    let status = loop {
        match child.try_wait().context("polling scip-go")? {
            Some(s) => break s,
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                anyhow::bail!("scip-go timed out after {TIMEOUT_SECS}s");
            }
            None => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    };

    let mut stderr_out = String::new();
    if let Some(mut err) = child.stderr.take() {
        use std::io::Read;
        let _ = err.read_to_string(&mut stderr_out);
    }

    anyhow::ensure!(
        status.success(),
        "scip-go exited with {status}: {stderr_out}"
    );

    let output_size = std::fs::metadata(&output_path)
        .map(|m| m.len())
        .unwrap_or(0);
    tracing::info!("scip-go produced {output_size} bytes of SCIP output");

    travsr_lang_scip_reader::ingest(&output_path, corpus, Language::Go, root)
}

fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("travsr_lang_go=info".parse().unwrap()),
        )
        .init();

    run_plugin(GoPhaseB);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }

    /// `(caller_path, caller_line, callee signature)` for every reference.
    fn refs(resp: &InvokeResponse) -> Vec<(String, u32, String)> {
        resp.refs
            .iter()
            .filter_map(|r| {
                let callee = resp.nodes.iter().find(|n| n.id == r.callee_id)?;
                let sig = callee.vname.signature.clone();
                Some((r.caller_path.clone(), r.caller_line, sig))
            })
            .collect()
    }

    /// Two modules in one `go.work` that call each other: Go limits `./...` to
    /// the root module, so `lib` was never loaded and neither its own calls nor
    /// the calls into it were traced.
    #[test]
    fn calls_are_traced_in_and_between_workspace_modules() {
        if !scip_go_available() {
            eprintln!("scip-go not installed; skipping");
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        write(root, "go.work", "go 1.22\n\nuse (\n\t.\n\t./lib\n)\n");
        write(root, "go.mod", "module example.com/app\n\ngo 1.22\n");
        write(root, "lib/go.mod", "module example.com/lib\n\ngo 1.22\n");
        write(
            root,
            "main.go",
            "package main\n\nimport \"example.com/lib\"\n\nfunc main() { lib.Hello() }\n",
        );
        write(root, "util/util.go", "package util\n\nfunc Shout() {}\n");
        write(
            root,
            "lib/lib.go",
            "package lib\n\nimport \"example.com/app/util\"\n\nfunc Hello() { inner() }\n\nfunc inner() { util.Shout() }\n",
        );

        let resp = run_scip_go(root, "test").expect("scip-go run");
        let refs = refs(&resp);
        let has = |path: &str, line: u32, callee: &str| {
            refs.iter()
                .any(|(p, l, s)| p == path && *l == line && s.contains(callee))
        };
        assert!(has("main.go", 5, "Hello"), "root to lib: {refs:?}");
        assert!(has("lib/lib.go", 5, "inner"), "inside lib: {refs:?}");
        assert!(has("lib/lib.go", 7, "Shout"), "lib to root: {refs:?}");
    }
}
