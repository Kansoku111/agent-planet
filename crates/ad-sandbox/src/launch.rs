//! What the platform code needs to start one command.

use std::path::PathBuf;

use crate::env::Environment;

/// The limits on a sandboxed command. Full access has none.
#[derive(Clone, Debug)]
pub(crate) enum Confinement {
    ReadOnly {
        /// Windows only: a private folder for temp files, the one place the
        /// command may write. Without it PowerShell starts in
        /// ConstrainedLanguage mode.
        #[cfg_attr(not(windows), allow(dead_code))]
        scratch: Option<PathBuf>,
    },
    Writable {
        /// Canonical folders, the working directory first.
        roots: Vec<PathBuf>,
        /// A private folder that stands in for the system temp folder.
        temp_dir: PathBuf,
    },
}

pub(crate) struct LaunchSpec {
    /// The shell's full path followed by its arguments.
    pub(crate) argv: Vec<String>,
    pub(crate) cwd: PathBuf,
    pub(crate) env: Environment,
    pub(crate) confinement: Option<Confinement>,
}
