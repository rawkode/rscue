//! Differential formatter checks for source files from the pinned Go CUE checkout.
use std::io::{Seek, Write};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use rayon::prelude::*;
use rscue_parser::format::{Options, format_source};

use crate::{GoCueOracle, fixture_path, load_txtar_dir, runner::exec_command_with_timeout};

fn reference(bin: &Path, name: &str, src: &str, simplify: bool) -> Option<String> {
    let mut input = tempfile::tempfile().expect("temporary formatter input");
    input.write_all(src.as_bytes()).unwrap();
    input.rewind().unwrap();
    let mut cmd = Command::new(bin);
    // Standalone examples include both legacy and experimental syntax.
    cmd.args(["fmt", "--language-version=v0.17.0"]);
    if simplify {
        cmd.arg("-s");
    }
    cmd.arg("-")
        .stdin(input)
        .env("CUE_REGISTRY", "none")
        .env_remove("CUE_EXPERIMENT");
    let output = exec_command_with_timeout(&mut cmd, Some(Duration::from_secs(20))).unwrap();
    assert!(
        !output.timed_out && output.exit_code >= 0,
        "Go CUE failed on {name}: {}",
        output.stderr
    );
    // The syntax corpus also includes deliberately malformed examples.
    output.passed.then_some(output.stdout)
}

#[test]
fn upstream_formatter() {
    let oracle = GoCueOracle::discover();
    let dirs = [
        (fixture_path("cue/cue/format/testdata"), ".input"),
        (fixture_path("cue/cue/testdata"), ".cue"),
    ];
    if dirs.iter().any(|(dir, _)| !dir.is_dir()) || oracle.version().is_err() {
        eprintln!("Skipping upstream_formatter without the CUE checkout and Go CUE binary");
        return;
    }
    let mut files = Vec::new();
    for (dir, ext) in dirs {
        for (path, archive) in load_txtar_dir(&dir).unwrap() {
            for f in archive.files {
                if f.name.ends_with(ext) && !f.name.starts_with("out/") {
                    files.push((format!("{} / {}", path.display(), f.name), f.data));
                }
            }
        }
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .stack_size(16 * 1024 * 1024)
        .build()
        .unwrap();
    for simplify in [false, true] {
        let opts = Options {
            simplify,
            ..Default::default()
        };
        let checked = pool.install(|| {
            files
                .par_iter()
                .filter(|(name, src)| {
                    let Some(expected) = reference(oracle.bin_path(), name, src, simplify) else {
                        return false;
                    };
                    let actual = format_source(src, opts)
                        .unwrap_or_else(|err| panic!("{name} simplify={simplify}: {err:?}"));
                    assert_eq!(actual, expected, "{name} simplify={simplify}");
                    assert_eq!(
                        format_source(&actual, opts).as_ref(),
                        Ok(&actual),
                        "second pass on {name} simplify={simplify}"
                    );
                    true
                })
                .count()
        });
        eprintln!(
            "formatter simplify={simplify}: {checked} exact and idempotent, {} rejected by Go CUE",
            files.len() - checked
        );
        assert!(checked > 0, "No compatible CUE files found");
    }
}
