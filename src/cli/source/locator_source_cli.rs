use super::propose::SourceProposeArgs;
use arbitrary::Arbitrary;
use facet::Facet;
use figue as args;

/// Inert source-location planning. Does not discover, clone or move files.
#[derive(Facet, Arbitrary, Debug, PartialEq)]
pub struct SourceArgs {
    #[facet(args::subcommand)]
    pub command: SourceCommand,
}

#[derive(Facet, Arbitrary, Debug, PartialEq)]
#[repr(u8)]
pub enum SourceCommand {
    /// Propose a clone destination from an explicit URL and root. No network or cloning.
    Propose(SourceProposeArgs),
}

impl SourceArgs {
    /// # Errors
    /// Returns an error when the supplied URL/root is invalid or JSON serialization fails.
    pub fn invoke(self) -> eyre::Result<()> {
        match self.command {
            SourceCommand::Propose(args) => args.invoke(),
        }
    }
}
