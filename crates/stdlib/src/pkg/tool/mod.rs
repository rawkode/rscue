//! Pure schemas for workflow tasks. The CUE definitions are from the CUE
//! v0.18.0 builtin package descriptors in pkg/tool/*/pkg.go (copyright The
//! CUE Authors, Apache License 2.0). Retain the leading blank line in each
//! descriptor so source locations match CUE. There are no task runners here.

/// Import paths and embedded CUE definitions for source-backed builtins.
pub const PACKAGES: &[(&str, &str)] = &[
    ("tool/cli", include_str!("cli.cue")),
    ("tool/exec", include_str!("exec.cue")),
    ("tool/file", include_str!("file.cue")),
    ("tool/http", include_str!("http.cue")),
    ("tool/os", include_str!("os.cue")),
];

/// A source-backed builtin is compiled and scoped like any other CUE package.
pub fn source(path: &str) -> Option<&'static str> {
    PACKAGES
        .iter()
        .find_map(|&(p, source)| (p == path).then_some(source))
}
