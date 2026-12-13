//! Clap-derived CLI argument definitions matching Go `cue` CLI conventions.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use rscue_export::ExportFormat;
use rscue_loader::modedit::ModuleEdit;
use rscue_parser::FileForm;

mod mod_compat;
pub(crate) use mod_compat::{pflag_bool, try_parse_mod};

/// Schema dialect, independent of the encoding used to write the document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchemaDialect {
    JsonSchema,
    OpenApi,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchemaOutput {
    pub dialect: SchemaDialect,
    pub encoding: ExportFormat,
    pub compact: bool,
    pub indent_sequences: bool,
    pub all_schemas: bool,
}

/// Output encoding accepted by `--out`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum OutputFormatArg {
    Cue,
    Json,
    #[value(alias = "yml")]
    Yaml,
    Toml,
    #[value(alias = "txt")]
    Text,
    Binary,
    #[value(skip)]
    CueCompact,
    #[value(skip)]
    JsonCompact,
    #[value(skip)]
    YamlUnindented,
    #[value(skip)]
    Schema(SchemaOutput),
    /// Apply protobuf's wire representation to the requested data encoding.
    #[value(skip)]
    Protobuf {
        encoding: ExportFormat,
        compact: bool,
        indent_sequences: bool,
    },
    /// A form qualifier may leave the encoding to the output extension.
    #[value(skip)]
    Qualified {
        form: FileForm,
        explicit_cue: bool,
        compact: bool,
    },
}

impl OutputFormatArg {
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        let mut form = None;
        let mut encoding = None;
        let mut compact = None;
        let mut indent_sequences = None;
        let mut protobuf = false;
        let mut dialect = None;
        let mut all_schemas = None;
        for part in value.split('+') {
            if part == "pb" {
                protobuf = true;
            } else if matches!(part, "jsonschema" | "openapi") {
                let schema = if part == "jsonschema" {
                    SchemaDialect::JsonSchema
                } else {
                    SchemaDialect::OpenApi
                };
                if dialect.replace(schema).is_some() {
                    return Err("invalid tag combination".into());
                }
            } else if let Some(f) = FileForm::parse(part) {
                if form.replace(f).is_some() {
                    return Err("invalid tag combination".into());
                }
            } else if let Ok(e) = Self::from_str(part, true) {
                if encoding.replace(e).is_some() {
                    return Err("invalid tag combination".into());
                }
            } else {
                let (tag, raw) = part.split_once('=').unwrap_or((part, "true"));
                let setting = match tag {
                    "compact" => &mut compact,
                    "allSchemas" => &mut all_schemas,
                    "indentSequences" => &mut indent_sequences,
                    "xml" | "ini" => return Err(format!("unsupported encoding {tag:?}")),
                    _ => return Err(format!("unknown filetype {tag}")),
                };
                *setting = Some(pflag_bool(raw).map_err(|err| format!("{tag} {err}"))?);
            }
        }
        if all_schemas.is_some() && dialect != Some(SchemaDialect::OpenApi) {
            return Err(r#"field "allSchemas" not allowed"#.into());
        }
        for (tag, setting, allowed) in [
            (
                "compact",
                compact,
                matches!(encoding, Some(Self::Cue | Self::Json)),
            ),
            (
                "indentSequences",
                indent_sequences,
                encoding == Some(Self::Yaml),
            ),
        ] {
            if setting.is_some() && !allowed {
                let Some(e) = encoding else {
                    if dialect.is_some() {
                        return Err(format!("field {tag:?} not allowed"));
                    }
                    return Err(format!("tag {tag} is not allowed in this context"));
                };
                let name = ExportFormat::from(e).as_str();
                return Err(format!("field {tag:?} not allowed for encoding {name:?}"));
            }
        }
        if protobuf {
            if dialect.is_some() || matches!(encoding, Some(Self::Text | Self::Binary)) {
                return Err("invalid tag combination".into());
            }
            return Ok(Self::Protobuf {
                encoding: encoding.ok_or(r#"unsupported encoding "binarypb""#)?.into(),
                compact: compact.unwrap_or(false),
                indent_sequences: indent_sequences.unwrap_or(true),
            });
        }
        if let Some(dialect) = dialect {
            if form == Some(FileForm::Data) || matches!(encoding, Some(Self::Text | Self::Binary)) {
                return Err("invalid tag combination".into());
            }
            return Ok(Self::Schema(SchemaOutput {
                dialect,
                encoding: encoding
                    .map(ExportFormat::from)
                    .unwrap_or(ExportFormat::Json),
                compact: compact.unwrap_or(false),
                indent_sequences: indent_sequences.unwrap_or(true),
                all_schemas: all_schemas.unwrap_or(false),
            }));
        }
        let Some(base) = encoding else {
            return Ok(Self::Qualified {
                form: form.ok_or_else(|| "no encoding specified".to_string())?,
                explicit_cue: false,
                compact: false,
            });
        };
        let output = match base {
            Self::Cue if compact == Some(true) => Self::CueCompact,
            Self::Json if compact == Some(true) => Self::JsonCompact,
            Self::Yaml if indent_sequences == Some(false) => Self::YamlUnindented,
            _ => base,
        };
        if let Some(form) = form
            && base == Self::Cue
        {
            return Ok(Self::Qualified {
                form,
                explicit_cue: true,
                compact: output == Self::CueCompact,
            });
        }
        Ok(output)
    }

    pub(crate) fn data_encoding(self) -> (Self, bool) {
        let Self::Protobuf {
            encoding,
            compact,
            indent_sequences,
        } = self
        else {
            return (self, false);
        };
        let base = match encoding {
            ExportFormat::Cue if compact => Self::CueCompact,
            ExportFormat::Json if compact => Self::JsonCompact,
            ExportFormat::Yaml if !indent_sequences => Self::YamlUnindented,
            ExportFormat::Cue => Self::Cue,
            ExportFormat::Json => Self::Json,
            ExportFormat::Yaml => Self::Yaml,
            ExportFormat::Toml => Self::Toml,
            ExportFormat::Binary => Self::Binary,
            ExportFormat::Text => Self::Text,
        };
        (base, true)
    }
}

impl From<OutputFormatArg> for ExportFormat {
    #[inline]
    fn from(arg: OutputFormatArg) -> Self {
        match arg {
            OutputFormatArg::Cue
            | OutputFormatArg::CueCompact
            | OutputFormatArg::Qualified { .. } => ExportFormat::Cue,
            OutputFormatArg::Json | OutputFormatArg::JsonCompact => ExportFormat::Json,
            OutputFormatArg::Yaml | OutputFormatArg::YamlUnindented => ExportFormat::Yaml,
            OutputFormatArg::Toml => ExportFormat::Toml,
            OutputFormatArg::Text => ExportFormat::Text,
            OutputFormatArg::Binary => ExportFormat::Binary,
            OutputFormatArg::Schema(format) => format.encoding,
            OutputFormatArg::Protobuf { encoding, .. } => encoding,
        }
    }
}

/// Older editors pass Go-style -listen and --listen.timeout. Only rewrite
/// known LSP flags after identifying the command, never filenames or values.
pub(crate) fn normalize_lsp_flags(args: &mut [std::ffi::OsString]) {
    if !args.iter().any(|a| a == "lsp") {
        return;
    }
    let words: Vec<_> = args
        .iter()
        .skip(1)
        .map(|a| a.to_str().unwrap_or(""))
        .collect();
    let Some(i) = mod_compat::command_position(&words) else {
        return;
    };
    if words[i] != "lsp" {
        return;
    }
    let mut argument = false;
    for arg in &mut args[i + 2..] {
        if std::mem::take(&mut argument) {
            continue;
        }
        if arg == "--" {
            break;
        }
        let Some(text) = arg.to_str().filter(|s| s.starts_with('-')) else {
            continue;
        };
        let name = text.split('=').next().unwrap_or(text);
        let flag = name.trim_start_matches('-').replace('.', "-");
        if matches!(
            flag.as_str(),
            "listen" | "listen-timeout" | "remote" | "remote-listen-timeout"
        ) {
            argument = name == text;
            *arg = format!("--{flag}{}", &text[name.len()..]).into();
        }
    }
}

pub(crate) fn clap_error(err: clap::Error) -> (i32, String) {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    if err.kind() == ErrorKind::ValueValidation
        && let Some(ContextValue::String(arg)) = err.get(ContextKind::InvalidArg)
        && arg.starts_with("--out ")
        && let Some(reason) = std::error::Error::source(&err)
    {
        return (1, format!("{reason}\n"));
    }
    if err.kind() == ErrorKind::UnknownArgument
        && let Some(ContextValue::String(arg)) = err.get(ContextKind::InvalidArg)
        && let Some(short) = arg.strip_prefix('-').filter(|v| v.len() == 1 && *v != "-")
    {
        return (1, format!("unknown shorthand flag: '{short}' in {arg}\n"));
    }
    if err.kind() == ErrorKind::InvalidSubcommand
        && let Some(ContextValue::String(arg)) = err.get(ContextKind::InvalidSubcommand)
    {
        return (1, format!("unknown command {arg:?} for \"cue\"\n"));
    }
    (err.exit_code(), err.to_string())
}

/// Top-level `rscue` CLI parser.
#[derive(Clone, Debug, Parser, PartialEq, Eq)]
#[command(
    name = "rscue",
    version = env!("CARGO_PKG_VERSION"),
    about = "Fast CUE evaluator, exporter, and validator in Rust",
    disable_version_flag = true
)]
pub struct Cli {
    /// Print all available errors instead of stopping early.
    #[arg(short = 'E', long = "all-errors", global = true)]
    pub all_errors: bool,

    /// Change working directory before running command.
    #[arg(short = 'C', long = "chdir", global = true, value_name = "DIR")]
    pub chdir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

/// Supported CLI subcommands.
#[derive(Clone, Debug, Subcommand, PartialEq, Eq)]
pub enum Command {
    /// Run a CUE language server over stdio, TCP, or a Unix socket.
    Lsp(LspArgs),
    /// Execute a workflow defined in a trusted _tool.cue file.
    Cmd(CmdArgs),
    /// Generate CUE definitions from other languages.
    Get(GetArgs),
    /// Convert external files and schemas into CUE.
    Import(ImportArgs),
    /// Print consolidated configuration and schemas.
    Def(DefArgs),
    /// Remove redundant fields while preserving the evaluated output.
    Trim(TrimArgs),
    /// Rewrite CUE files to use newer syntax.
    Fix(FixArgs),
    /// Rewrite CUE source in standard format.
    Fmt(FmtArgs),
    /// Evaluate, validate, and print a CUE configuration.
    Eval(EvalArgs),
    /// Evaluate a configuration and export concrete data (JSON by default).
    Export(ExportArgs),
    /// Validate CUE configurations and data files.
    Vet(VetArgs),
    /// Print `rscue` version and build metadata.
    Version(VersionArgs),
    /// Log into a CUE registry.
    Login(LoginArgs),
    /// Module maintenance.
    Mod(ModArgs),
}

/// Arguments for `rscue fmt`.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct FmtArgs {
    /// Report files that would change and exit unsuccessfully.
    #[arg(long)]
    pub check: bool,
    /// Display unified diffs without rewriting files.
    #[arg(short = 'd', long)]
    pub diff: bool,
    /// Recursively format file paths instead of package patterns.
    #[arg(long)]
    pub files: bool,
    /// Fallback language version for files outside modules.
    #[arg(long)]
    pub language_version: Option<String>,
    /// Simplify output.
    #[arg(short = 's', long)]
    pub simplify: bool,
    /// File paths or package patterns. Use - for stdin.
    pub inputs: Vec<String>,
}

/// Arguments for `rscue fix`.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct FixArgs {
    /// Apply a comma-separated list of experiments, or all applicable ones.
    #[arg(long = "exp", value_delimiter = ',')]
    pub experiments: Vec<String>,
    /// Write files that convert even when other files fail.
    #[arg(short = 'f', long)]
    pub force: bool,
    /// Simplify output.
    #[arg(short = 's', long)]
    pub simplify: bool,
    #[arg(long)]
    pub remove_list_commas: bool,
    /// Language version for files outside a module.
    #[arg(long)]
    pub language_version: Option<String>,
    /// Packages, files, or - for stdin. Defaults to the entire module.
    pub inputs: Vec<String>,
}

/// Arguments for `rscue trim`.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct TrimArgs {
    /// Only simulate trimming.
    #[arg(short = 'n', long)]
    pub dry_run: bool,
    /// Overwrite an existing output file.
    #[arg(short = 'f', long)]
    pub force: bool,
    /// Fallback language version for files outside a module.
    #[arg(long)]
    pub language_version: Option<String>,
    /// Write to a single file or - for stdout.
    #[arg(short = 'o', long)]
    pub outfile: Option<PathBuf>,
    #[arg(short = 's', long)]
    pub simplify: bool,
    /// Report removed fields and their source locations.
    #[arg(long)]
    pub trace: bool,
    /// CUE packages, files, or - for stdin.
    pub inputs: Vec<String>,
}

/// Group records and place values under paths computed from the input.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct PlacementArgs {
    /// Concatenate input objects into a list.
    #[arg(long)]
    pub list: bool,
    /// Merge input objects for evaluation and export. Vet checks each record independently.
    #[arg(long, num_args = 0..=1, require_equals=true, default_missing_value="true")]
    pub merge: Option<bool>,
    /// Place each data value under a CUE label or path.
    #[arg(short = 'l', long = "path")]
    pub paths: Vec<String>,
    /// Make source file and record information available to path expressions.
    #[arg(long)]
    pub with_context: bool,
}

/// Shared data placement and output flags for def and import.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct ConversionArgs {
    #[command(flatten)]
    pub placement: PlacementArgs,
    /// Overwrite existing regular output files.
    #[arg(short = 'f', long)]
    pub force: bool,
    /// Language version for input outside a module.
    #[arg(long)]
    pub language_version: Option<String>,
    /// Output filename or - for stdout.
    #[arg(short = 'o', long)]
    pub outfile: Option<PathBuf>,
    /// Package name for CUE output.
    #[arg(short = 'p', long)]
    pub package: Option<String>,
    /// Select a schema for non-CUE values.
    #[arg(short = 'd', long = "schema")]
    pub schemas: Vec<String>,
    /// Search path for imported Protocol Buffers.
    #[arg(short = 'I', long = "proto_path")]
    pub proto_paths: Vec<PathBuf>,
    /// How to represent protocol buffer enums.
    #[arg(long = "proto_enum", value_parser = ["int", "json"])]
    pub proto_enum: Option<String>,
}

/// Arguments for `rscue def`.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct DefArgs {
    #[command(flatten)]
    pub data: ConversionArgs,
    /// Select one or more expressions from the configuration.
    #[arg(short = 'e', long = "expression")]
    pub expressions: Vec<String>,
    /// Expand references to non-standard imports.
    #[arg(long)]
    pub inline_imports: bool,
    /// Inject tag values.
    #[arg(short = 't', long = "inject")]
    pub inject: Vec<String>,
    #[arg(short = 'T', long)]
    pub inject_vars: bool,
    #[arg(short = 'A', long)]
    pub show_attributes: bool,
    /// Output encoding. The default is CUE.
    #[arg(long)]
    pub out: Option<String>,
    /// Package patterns, paths, or - for stdin.
    pub inputs: Vec<String>,
}

/// Arguments for `rscue import`.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct ImportArgs {
    #[command(flatten)]
    pub data: ConversionArgs,
    /// Show the files that would be created.
    #[arg(long)]
    pub dry_run: bool,
    /// Select directory inputs by extension.
    #[arg(long = "ext")]
    pub extensions: Vec<String>,
    /// Write separate files for individual records.
    #[arg(long)]
    pub files: bool,
    /// Match directory entries by regular expression.
    #[arg(short = 'n', long)]
    pub name: Option<String>,
    /// Lift embedded data strings into structured expressions.
    #[arg(short = 'R', long)]
    pub recursive: bool,
    /// Optional format followed by filenames, directories, ./... or -.
    pub inputs: Vec<String>,
}

/// Arguments for `rscue get`.
#[derive(Clone, Debug, Args, PartialEq, Eq)]
pub struct GetArgs {
    #[command(subcommand)]
    pub command: GetLanguage,
}

#[derive(Clone, Debug, PartialEq, Eq, Subcommand)]
pub enum GetLanguage {
    /// Generate version packages from Kubernetes CustomResourceDefinitions.
    Crd(GetCrdArgs),
    /// Generate CUE definitions from Go package declarations.
    Go(GetGoArgs),
}

/// Arguments for Kubernetes CRD conversion.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct GetCrdArgs {
    /// Select one group when the input contains several groups.
    #[arg(short = 'g', long)]
    pub group: Option<String>,
    /// Target language version for the generated packages.
    #[arg(long)]
    pub language_version: Option<String>,
    /// Individual YAML or JSON files. Use yaml: - or json: - for stdin.
    pub files: Vec<String>,
}

#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct GetGoArgs {
    /// Codec priority for struct tags.
    #[arg(long, default_value = "json,yaml")]
    pub codec: String,
    /// Write files alongside packages in the main module.
    #[arg(long)]
    pub local: bool,
    /// Comma-separated selectors for declarations or methods to omit.
    #[arg(long)]
    pub omit: Vec<String>,
    #[arg(long, hide = true)]
    pub exclude: Option<String>,
    /// Generate a single file for a single package.
    #[arg(long)]
    pub outfile: Option<PathBuf>,
    /// Override the package name in generated files.
    #[arg(short = 'p', long)]
    pub package: Option<String>,
    /// Fallback language version outside a module.
    #[arg(long)]
    pub language_version: Option<String>,
    /// Show generated files.
    #[arg(short = 'v', long)]
    pub verbose: bool,
    /// Go package paths or directory patterns.
    pub packages: Vec<String>,
}

/// Arguments for `rscue cmd`.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct CmdArgs {
    /// Set a build tag or inject a field value (key=value).
    #[arg(short = 't', long = "inject")]
    pub inject: Vec<String>,
    /// Enable system tag variables.
    #[arg(short = 'T', long = "inject-vars", action = clap::ArgAction::Set,
        default_value_t = true, require_equals = true, num_args = 0..=1, default_missing_value = "true")]
    pub inject_vars: bool,
    /// Fallback language version outside modules.
    #[arg(long)]
    pub language_version: Option<String>,
    /// Name under the top-level command field.
    pub name: String,
    /// Package or CUE files and any additional data.
    pub inputs: Vec<String>,
}

/// Arguments for `rscue lsp`.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct LspArgs {
    /// Listen for multiple sessions (host:port or unix;PATH).
    #[arg(long, value_name = "ADDRESS", conflicts_with = "remote")]
    pub listen: Option<String>,
    /// Stop when the daemon has no connections for this duration.
    #[arg(long, value_name = "DURATION")]
    pub listen_timeout: Option<String>,
    /// Forward stdio to a daemon, or use auto to start a private daemon.
    #[arg(long, value_name = "ADDRESS")]
    pub remote: Option<String>,
    /// Idle lifetime of an automatically started daemon.
    #[arg(long, value_name = "DURATION", default_value = "1m")]
    pub remote_listen_timeout: String,
    #[arg(short = 'i', long, hide = true)]
    pub ignore: bool,
    /// The optional serve command is equivalent to running lsp.
    #[arg(value_name = "serve")]
    pub subcommands: Vec<String>,
}

/// Arguments for `rscue mod`.
#[derive(Clone, Debug, Args, PartialEq, Eq)]
pub struct ModArgs {
    #[command(subcommand)]
    pub command: ModCommand,
}

/// `rscue mod` subcommands.
#[derive(Clone, Debug, Subcommand, PartialEq, Eq)]
pub enum ModCommand {
    /// Edit cue.mod/module.cue.
    Edit(ModEditArgs),
    /// Fix a legacy cue.mod/module.cue file.
    Fix,
    /// Add and upgrade module dependencies.
    Get(ModGetArgs),
    /// Initialize a new module in the current directory.
    #[command(args_override_self = true)]
    Init(ModInitArgs),
    /// Mirror module content between registries.
    #[command(args_override_self = true)]
    Mirror(ModMirrorArgs),
    /// Publish the current module to a registry.
    #[command(args_override_self = true)]
    Publish(ModPublishArgs),
    /// Start a local in-memory module registry.
    Registry(ModRegistryArgs),
    /// Rename the current module and its internal imports.
    Rename(ModRenameArgs),
    /// Upgrade the module language version.
    Upgrade(ModUpgradeArgs),
    /// Show how module paths resolve to registry references.
    #[command(args_override_self = true)]
    Resolve(ModResolveArgs),
    /// Download and tidy module dependencies.
    #[command(args_override_self = true)]
    Tidy(ModTidyArgs),
}

/// Ordered editing operations for `rscue mod edit`.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct ModEditArgs {
    // The compatibility parser validates and appends edits as it encounters each flag.
    #[arg(skip)]
    pub edits: Vec<ModuleEdit>,
}

/// Arguments for `rscue mod get <module>[@version] ...`.
#[derive(Clone, Debug, Args, PartialEq, Eq)]
pub struct ModGetArgs {
    #[arg(required = true)]
    pub args: Vec<String>,
}

/// Arguments for `rscue mod mirror [module...]`.
#[derive(Clone, Debug, Args, PartialEq, Eq)]
pub struct ModMirrorArgs {
    pub modules: Vec<String>,

    #[arg(
        short = 'a',
        long = "all-versions",
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        default_value = "false",
        value_parser = pflag_bool
    )]
    pub all_versions: bool,

    #[arg(
        short = 'n',
        long = "dry-run",
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        default_value = "false",
        value_parser = pflag_bool
    )]
    pub dry_run: bool,

    #[arg(
        short = 'm',
        long = "mod",
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        default_value = "false",
        value_parser = pflag_bool
    )]
    pub use_mod: bool,

    #[arg(
        long = "no-deps",
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        default_value = "false",
        value_parser = pflag_bool
    )]
    pub no_deps: bool,

    #[arg(long)]
    pub from: Option<String>,

    #[arg(long)]
    pub to: Option<String>,
}

/// Arguments for `rscue mod publish <version>`.
#[derive(Clone, Debug, Args, PartialEq, Eq)]
pub struct ModPublishArgs {
    pub version: String,

    #[arg(
        short = 'n',
        long,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        default_value = "false",
        value_parser = pflag_bool
    )]
    pub dry_run: bool,

    /// Print publish information as JSON (implies dry run).
    #[arg(
        long,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        default_value = "false",
        value_parser = pflag_bool
    )]
    pub json: bool,

    /// Write an OCI image layout to this directory (implies dry run).
    #[arg(long)]
    pub out: Option<String>,
}

/// Arguments for `rscue mod init [module]`.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct ModInitArgs {
    /// Module path; `cue.example` when omitted. Counted by the command, as in Go `cue`.
    pub args: Vec<String>,

    /// Kept for compatibility with Go `cue`; it has no effect.
    #[arg(
        short = 'f',
        long,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        default_value = "false",
        value_parser = pflag_bool
    )]
    pub force: bool,

    /// Source kind (`git` or `self`) recorded in the module file.
    #[arg(long, default_value = "")]
    pub source: String,

    /// Language version recorded in the module file; `current` is this build's.
    #[arg(long = "language-version", default_value = "current")]
    pub language_version: String,
}

/// Arguments for `rscue mod registry [listen-address]`.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct ModRegistryArgs {
    pub address: Option<String>,
}

/// Arguments for `rscue mod rename`.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct ModRenameArgs {
    pub module: String,
}

/// Arguments for `rscue mod upgrade`.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct ModUpgradeArgs {
    pub version: String,
    #[arg(short = 'f', long)]
    pub force: bool,
}

/// Arguments for `rscue mod resolve [module[@version] ...]`.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct ModResolveArgs {
    /// Module paths, optionally with a version; `.` (the default) is the current module.
    pub args: Vec<String>,

    /// Resolve every dependency of the current module.
    #[arg(
        long,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        default_value = "false",
        value_parser = pflag_bool
    )]
    pub deps: bool,
}

/// Arguments for `rscue mod tidy`.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct ModTidyArgs {
    /// Check for tidiness after fetching dependencies.
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true", value_name = "BOOL")]
    pub check: Option<String>,

    /// Update only cue.mod/local-module.cue.
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true", value_name = "BOOL")]
    pub local_only: Option<String>,

    /// Count unexpected arguments in the command to match Go's error.
    #[arg(hide = true)]
    pub args: Vec<String>,
}

/// Arguments for `rscue login`.
#[derive(Clone, Default, Args, PartialEq, Eq)]
#[command(long_about = "Log into a CUE registry via the OAuth 2.0 Device Authorization Grant.
Without an argument, CUE_REGISTRY is used if it points to a single registry.

Use the --token flag to provide a token generated via the web interface,
removing the need for a human to interact with the OAuth device flow.

Once the authorization is successful, a token is stored in a logins.json file
inside $CUE_CONFIG_DIR; see 'cue help environment'.")]
pub struct LoginArgs {
    /// Registry to log into, in `CUE_REGISTRY` syntax.
    pub registry: Option<String>,

    /// Provide an access token rather than starting the OAuth device flow.
    #[arg(long)]
    pub token: Option<String>,
}

/// The token is a credential, so it is never printed.
impl std::fmt::Debug for LoginArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginArgs")
            .field("registry", &self.registry)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Arguments for `rscue eval`.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct EvalArgs {
    #[command(flatten)]
    pub placement: PlacementArgs,
    /// Show evaluation errors inline as commented bottom values in CUE output.
    #[arg(short = 'i', long = "ignore")]
    pub ignore: bool,

    /// Fallback language version for files outside modules.
    #[arg(long)]
    pub language_version: Option<String>,

    /// Evaluate only these CUE expressions (repeatable).
    #[arg(short = 'e', long = "expression", value_name = "EXPR")]
    pub expressions: Vec<String>,

    /// Set the value of a `@tag(...)` field (`key=val` or `key`).
    #[arg(short = 't', long = "inject", value_name = "TAG")]
    pub inject: Vec<String>,

    /// Inject system variables (`os`, `arch`, `cwd`, `username`, `hostname`, `rand`) in tags.
    #[arg(short = 'T', long = "inject-vars")]
    pub inject_vars: bool,

    /// Encoding (default cue). Supports json+compact, cue+compact and yaml+indentSequences=false.
    #[arg(long = "out", value_name = "FMT", value_parser = OutputFormatArg::parse)]
    pub out: Option<OutputFormatArg>,

    /// Show optional and hidden fields as well as definitions.
    #[arg(short = 'a', long = "all")]
    pub all: bool,

    /// Require the evaluation to be concrete.
    #[arg(
        short = 'c',
        long = "concrete",
        value_name = "BOOL",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true"
    )]
    pub concrete: Option<bool>,

    /// Expression to select schema for evaluating values in non-CUE files.
    #[arg(short = 'd', long = "schema", value_name = "SCHEMA")]
    pub schemas: Vec<String>,

    /// Display hidden fields (`_foo`).
    #[arg(short = 'H', long = "show-hidden")]
    pub show_hidden: bool,

    /// Display optional fields (`foo?`).
    #[arg(short = 'O', long = "show-optional")]
    pub show_optional: bool,

    /// Display field and struct attributes (`@attr(...)`).
    #[arg(short = 'A', long = "show-attributes")]
    pub show_attributes: bool,

    /// Replace an existing regular output file.
    #[arg(short = 'f', long)]
    pub force: bool,

    /// Output file path or `-` for stdout.
    #[arg(short = 'o', long = "outfile", value_name = "PATH")]
    pub outfile: Option<PathBuf>,

    /// Package name for non-CUE files and CUE output.
    #[arg(short = 'p', long = "package", value_name = "PKG")]
    pub package: Option<String>,

    /// Include `*_test.cue` files when loading packages.
    #[arg(long = "tests")]
    pub tests: bool,

    /// Include `*_tool.cue` files when loading packages.
    #[arg(long = "tools")]
    pub tools: bool,

    /// Input targets (packages, directories, `.cue`, `.json`, `.yaml` files; defaults to `.`).
    #[arg(value_name = "INPUTS")]
    pub inputs: Vec<String>,
}

impl EvalArgs {
    /// Returns the resolved output format (`cue` by default).
    #[inline]
    pub fn output_format(&self) -> ExportFormat {
        self.out.map_or(ExportFormat::Cue, ExportFormat::from)
    }

    /// Returns whether `-c` / `--concrete` is enabled.
    #[inline]
    pub fn is_concrete(&self) -> bool {
        self.concrete.unwrap_or(false)
    }
}

/// Arguments for `rscue export`.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct ExportArgs {
    /// Reproduce Go CUE v0.18.0 export quirks, including omitted dynamic fields.
    #[arg(long = "go-cue-0-18-compat")]
    pub go_cue_018_compat: bool,
    #[command(flatten)]
    pub placement: PlacementArgs,
    /// Fallback language version for files outside modules.
    #[arg(long)]
    pub language_version: Option<String>,

    /// Encoding (default json). Supports json+compact, cue+compact and yaml+indentSequences=false.
    #[arg(long = "out", value_name = "FMT", value_parser = OutputFormatArg::parse)]
    pub out: Option<OutputFormatArg>,

    /// Use Go-style HTML escaping (`<`, `>`, `&`, `\u2028`, `\u2029`) in JSON output.
    #[arg(
        long = "escape",
        value_name = "BOOL",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true"
    )]
    pub escape: Option<bool>,

    /// Emit compact single-line JSON instead of 4-space pretty-printed JSON.
    #[arg(long = "compact")]
    pub compact: bool,

    /// Export only these CUE expressions (repeatable).
    #[arg(short = 'e', long = "expression", value_name = "EXPR")]
    pub expressions: Vec<String>,

    /// Set the value of a `@tag(...)` field (`key=val` or `key`).
    #[arg(short = 't', long = "inject", value_name = "TAG")]
    pub inject: Vec<String>,

    /// Inject system variables in tags.
    #[arg(short = 'T', long = "inject-vars")]
    pub inject_vars: bool,

    /// Replace an existing regular output file.
    #[arg(short = 'f', long)]
    pub force: bool,

    /// Output file path or `-` for stdout.
    #[arg(short = 'o', long = "outfile", value_name = "PATH")]
    pub outfile: Option<PathBuf>,

    /// Package name for non-CUE files.
    #[arg(short = 'p', long = "package", value_name = "PKG")]
    pub package: Option<String>,

    /// Expression to select schema for evaluating values in non-CUE files.
    #[arg(short = 'd', long = "schema", value_name = "SCHEMA")]
    pub schemas: Vec<String>,

    /// Include `*_test.cue` files when loading packages.
    #[arg(long = "tests")]
    pub tests: bool,

    /// Include `*_tool.cue` files when loading packages.
    #[arg(long = "tools")]
    pub tools: bool,

    /// Input targets (defaults to `.`).
    #[arg(value_name = "INPUTS")]
    pub inputs: Vec<String>,
}

impl ExportArgs {
    /// Returns the resolved output format (`json` by default).
    #[inline]
    pub fn output_format(&self) -> ExportFormat {
        match self.out {
            None
            | Some(OutputFormatArg::Qualified {
                explicit_cue: false,
                ..
            }) => ExportFormat::Json,
            Some(out) => ExportFormat::from(out),
        }
    }

    /// Returns whether `--escape` is enabled.
    #[inline]
    pub fn escape_html(&self) -> bool {
        self.escape.unwrap_or(false)
    }
}

/// Arguments for `rscue vet`.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct VetArgs {
    #[command(flatten)]
    pub placement: PlacementArgs,
    /// Fallback language version for files outside modules.
    #[arg(long)]
    pub language_version: Option<String>,

    /// Require the evaluation to be concrete (`-c=false` allows incomplete instances).
    #[arg(
        short = 'c',
        long = "concrete",
        value_name = "BOOL",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true"
    )]
    pub concrete: Option<bool>,

    /// Expression to select schema for validating non-CUE data files (repeatable).
    #[arg(short = 'd', long = "schema", value_name = "SCHEMA")]
    pub schemas: Vec<String>,

    /// Set the value of a `@tag(...)` field (`key=val` or `key`).
    #[arg(short = 't', long = "inject", value_name = "TAG")]
    pub inject: Vec<String>,

    /// Inject system variables in tags.
    #[arg(short = 'T', long = "inject-vars")]
    pub inject_vars: bool,

    /// Package name for non-CUE files.
    #[arg(short = 'p', long = "package", value_name = "PKG")]
    pub package: Option<String>,

    /// Include `*_test.cue` files when loading packages.
    #[arg(long = "tests")]
    pub tests: bool,

    /// Include `*_tool.cue` files when loading packages.
    #[arg(long = "tools")]
    pub tools: bool,

    /// Input targets (defaults to `.`).
    #[arg(value_name = "INPUTS")]
    pub inputs: Vec<String>,
}

/// Arguments for `rscue version`.
#[derive(Clone, Debug, Default, Args, PartialEq, Eq)]
pub struct VersionArgs {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_eval_flags_and_defaults() {
        let cli = Cli::try_parse_from(["rscue", "eval"]).unwrap();
        assert!(!cli.all_errors);
        assert_eq!(cli.chdir, None);
        let Command::Eval(args) = cli.command else {
            panic!("expected eval");
        };
        assert_eq!(args.output_format(), ExportFormat::Cue);
        assert!(!args.is_concrete());
        assert!(args.inputs.is_empty());

        let cli_full = Cli::try_parse_from([
            "rscue",
            "eval",
            "-e",
            "a",
            "--expression",
            "b.c",
            "-t",
            "env=prod",
            "-t",
            "debug",
            "-T",
            "--out",
            "json",
            "-a",
            "-c",
            "-d",
            "#Schema",
            "-H",
            "-O",
            "-A",
            "-E",
            "-o",
            "out.json",
            "-p",
            "cuenv",
            "--tests",
            "--tools",
            "./projects/rawkode.academy",
            "data.yaml",
        ])
        .unwrap();
        assert!(cli_full.all_errors);
        let Command::Eval(a) = cli_full.command else {
            panic!("expected eval");
        };
        assert_eq!(a.expressions, vec!["a", "b.c"]);
        assert_eq!(a.inject, vec!["env=prod", "debug"]);
        assert!(a.inject_vars);
        assert_eq!(a.output_format(), ExportFormat::Json);
        assert!(a.all);
        assert!(a.is_concrete());
        assert_eq!(a.schemas, vec!["#Schema"]);
        assert!(a.show_hidden);
        assert!(a.show_optional);
        assert!(a.show_attributes);
        assert_eq!(a.outfile, Some(PathBuf::from("out.json")));
        assert_eq!(a.package.as_deref(), Some("cuenv"));
        assert!(a.tests);
        assert!(a.tools);
        assert_eq!(a.inputs, vec!["./projects/rawkode.academy", "data.yaml"]);
    }

    #[test]
    fn parse_export_flags() {
        let cli = Cli::try_parse_from(["rscue", "export"]).unwrap();
        let Command::Export(args) = cli.command else {
            panic!("expected export");
        };
        assert_eq!(args.output_format(), ExportFormat::Json);
        assert!(!args.escape_html());
        assert!(!args.compact);

        let cli2 = Cli::try_parse_from([
            "rscue",
            "-E",
            "export",
            "--out",
            "yaml",
            "--escape",
            "--compact",
            "-e",
            "config",
            "-t",
            "k=v",
            "-T",
            "-o",
            "-",
            "-p",
            "app",
            "./...",
        ])
        .unwrap();
        assert!(cli2.all_errors);
        let Command::Export(e) = cli2.command else {
            panic!("expected export");
        };
        assert_eq!(e.output_format(), ExportFormat::Yaml);
        assert!(e.escape_html());
        assert!(e.compact);
        assert_eq!(e.expressions, vec!["config"]);
        assert_eq!(e.inject, vec!["k=v"]);
        assert!(e.inject_vars);
        assert_eq!(e.outfile, Some(PathBuf::from("-")));
        assert_eq!(e.package.as_deref(), Some("app"));
        assert_eq!(e.inputs, vec!["./..."]);
    }

    #[test]
    fn parse_vet_concrete_tristate_and_schema() {
        let cli_default = Cli::try_parse_from(["rscue", "vet", "a.cue"]).unwrap();
        let Command::Vet(v0) = cli_default.command else {
            panic!("expected vet");
        };
        assert_eq!(v0.concrete, None);
        assert_eq!(v0.inputs, vec!["a.cue"]);

        let cli_true = Cli::try_parse_from(["rscue", "vet", "-c", "a.cue"]).unwrap();
        let Command::Vet(v1) = cli_true.command else {
            panic!("expected vet");
        };
        assert_eq!(v1.concrete, Some(true));
        assert_eq!(v1.inputs, vec!["a.cue"]);

        let cli_false = Cli::try_parse_from([
            "rscue",
            "vet",
            "-c=false",
            "-d",
            "#User",
            "-d",
            "#Base",
            "-E",
            "schema.cue",
            "data.json",
        ])
        .unwrap();
        assert!(cli_false.all_errors);
        let Command::Vet(v2) = cli_false.command else {
            panic!("expected vet");
        };
        assert_eq!(v2.concrete, Some(false));
        assert_eq!(v2.schemas, vec!["#User", "#Base"]);
        assert_eq!(v2.inputs, vec!["schema.cue", "data.json"]);
    }

    #[test]
    fn parse_version_and_chdir() {
        let cli = Cli::try_parse_from(["rscue", "-C", "/tmp", "version"]).unwrap();
        assert_eq!(cli.chdir, Some(PathBuf::from("/tmp")));
        assert!(matches!(cli.command, Command::Version(_)));
    }
}

#[cfg(test)]
mod login_args_tests {
    use super::LoginArgs;

    #[test]
    fn debug_hides_the_token() {
        let args = LoginArgs {
            registry: Some("r.example".into()),
            token: Some("appv1_secret".into()),
        };
        let printed = format!("{args:?}");
        assert!(!printed.contains("secret") && printed.contains("r.example"), "{printed}");
    }
}
