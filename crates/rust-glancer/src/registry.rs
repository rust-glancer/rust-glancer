use std::path::PathBuf;

use anyhow::Result;
use clap::Subcommand;
use rg_proc_macro_expander::registry::ProcExpanderRegistry;

#[derive(Debug, Subcommand)]
pub(crate) enum RegistryCommand {
    /// Validate registry bundles and run their expander tests.
    Check {
        /// Registry directory containing index.toml.
        #[arg(default_value = ".")]
        directory: PathBuf,
        /// Bundle paths from index.toml. Omit to test every bundle.
        bundles: Vec<String>,
    },
    /// Write a registry snapshot and print its SHA-256.
    Pack {
        /// Registry directory containing index.toml.
        directory: PathBuf,
        /// Output .rgpack file.
        destination: PathBuf,
    },
}

impl RegistryCommand {
    pub(crate) fn run(self) -> Result<()> {
        match self {
            Self::Check { directory, bundles } => {
                let count = ProcExpanderRegistry::check(&directory, &bundles)?;
                println!("{count} expander test cases passed");
            }
            Self::Pack {
                directory,
                destination,
            } => {
                println!("{}", ProcExpanderRegistry::pack(&directory, &destination)?);
            }
        }
        Ok(())
    }
}
