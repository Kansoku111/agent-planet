//! Settings, credentials, the model list and the providers of one data folder.
//!
//! - `settings.json`: [`settings::SettingsStore`].
//! - API keys and the ChatGPT sign-in: [`credentials::CredentialFile`].
//! - The models, their limits, reasoning levels and prices: [`catalog::Catalog`].
//! - The `ad_core::Provider` for a model: [`factory::ProviderFactory`].
//! - The user's own server and the models it lists: [`local_llm`].
//! - Importing from the old app, only when the user asks: [`legacy`].
//!
//! See the crate's README.

mod accounts_view;
pub mod catalog;
pub mod credentials;
pub mod factory;
mod fsio;
pub mod legacy;
pub mod local_llm;
pub mod model_value;
pub mod pricing;
pub mod settings;

pub use accounts_view::accounts_view;
pub use catalog::{Accounts, Catalog, ModelInfo, Snapshot};
pub use credentials::{ApiKeyKind, CredentialFile};
pub use factory::{BuildError, ProviderFactory};
pub use settings::{Settings, SettingsStore};
