//! Subcommand modules and cold-boundary [`CliCommand`] dispatch.

pub mod cmd;
pub mod def;
pub mod eval;
pub mod export;
pub mod fix;
pub mod fmt;
mod generated;
pub mod get;
pub mod import;
pub mod login;
pub mod lsp;
mod migration;
mod mod_common;
pub mod mod_edit;
pub mod mod_fix;
pub mod mod_get;
pub mod mod_init;
pub mod mod_mirror;
pub mod mod_publish;
pub mod mod_registry;
pub mod mod_rename;
pub mod mod_resolve;
pub mod mod_tidy;
pub mod mod_upgrade;
mod module_root;
pub(crate) mod placement;
mod proto;
mod render;
mod rewrite;
pub(crate) mod schema;
mod sources;
pub mod trim;
pub mod version;
pub mod vet;

pub use cmd::CmdCommand;
pub use def::DefCommand;
pub use eval::EvalCommand;
pub use export::ExportCommand;
pub use fix::FixCommand;
pub use fmt::FmtCommand;
pub use get::GetCommand;
pub use import::ImportCommand;
pub use login::LoginCommand;
pub use lsp::LspCommand;
pub use mod_edit::ModEditCommand;
pub use mod_fix::ModFixCommand;
pub use mod_get::ModGetCommand;
pub use mod_init::ModInitCommand;
pub use mod_mirror::ModMirrorCommand;
pub use mod_publish::ModPublishCommand;
pub use mod_registry::ModRegistryCommand;
pub use mod_rename::ModRenameCommand;
pub use mod_resolve::ModResolveCommand;
pub use mod_tidy::ModTidyCommand;
pub use mod_upgrade::ModUpgradeCommand;
pub use trim::TrimCommand;
pub use version::VersionCommand;
pub use vet::VetCommand;

use crate::args::{Cli, Command, ModCommand};
use crate::traits::CliCommand;

/// Converts parsed [`Cli`] into a boxed [`CliCommand`] trait object.
pub fn build_command(cli: Cli) -> Box<dyn CliCommand> {
    let all_errors = cli.all_errors;
    match cli.command {
        Command::Fmt(args) => Box::new(FmtCommand(args)),
        Command::Fix(args) => Box::new(FixCommand(args)),
        Command::Trim(args) => Box::new(TrimCommand(args)),
        Command::Def(args) => Box::new(DefCommand(args)),
        Command::Import(args) => Box::new(ImportCommand(args)),
        Command::Get(args) => Box::new(GetCommand(args)),
        Command::Cmd(args) => Box::new(CmdCommand(args)),
        Command::Lsp(args) => Box::new(LspCommand(args)),
        Command::Eval(args) => Box::new(EvalCommand::new(args, all_errors)),
        Command::Export(args) => Box::new(ExportCommand::new(args, all_errors)),
        Command::Vet(args) => Box::new(VetCommand::new(args, all_errors)),
        Command::Version(_) => Box::new(VersionCommand),
        Command::Login(args) => Box::new(LoginCommand::new(args)),
        Command::Mod(args) => match args.command {
            ModCommand::Edit(args) => Box::new(ModEditCommand::new(args)),
            ModCommand::Fix => Box::new(ModFixCommand),
            ModCommand::Get(args) => Box::new(ModGetCommand::new(args)),
            ModCommand::Init(args) => Box::new(ModInitCommand::new(args)),
            ModCommand::Mirror(args) => Box::new(ModMirrorCommand::new(args)),
            ModCommand::Publish(args) => Box::new(ModPublishCommand::new(args)),
            ModCommand::Registry(args) => Box::new(ModRegistryCommand(args)),
            ModCommand::Rename(args) => Box::new(ModRenameCommand(args)),
            ModCommand::Upgrade(args) => Box::new(ModUpgradeCommand(args)),
            ModCommand::Resolve(args) => Box::new(ModResolveCommand::new(args)),
            ModCommand::Tidy(args) => Box::new(ModTidyCommand::new(args)),
        },
    }
}
