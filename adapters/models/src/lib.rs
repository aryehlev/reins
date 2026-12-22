//! reins-models: live model adapters for the reins runtime.
//!
//! Each adapter implements [`reins_core::model::ModelProvider`] for the canonical chat
//! request of the protocol (specification section 7.7): it validates `args` as a `ChatRequest`,
//! maps it to the provider's streaming API, forwards `ChatDelta`s while the response streams, and
//! returns a `ChatOutput` whose `raw.<provider>` member holds everything the canonical form
//! cannot carry.
//!
//! * [`anthropic::AnthropicProvider`]: the Anthropic Messages API (provider `anthropic`).
//! * [`openai::OpenAiProvider`]: OpenAI-compatible chat completions (provider `openai`).
//! * [`router::Router`]: binds roles to providers (with fallbacks) and installs them into an
//!   agent configuration or engine builder.
//! * [`record::RecordingProvider`] and [`record::ReplayProvider`]: record calls of any provider
//!   to JSON Lines and replay them deterministically, without network access.
//!
//! Credentials are read from the runtime's environment only, never from configuration values,
//! and are removed from every error, delta and output. Redirects are never followed (see
//! [`client_builder`]), so the credential only goes to the configured server. The crate's
//! `README.md` shows how to use it; `docs/reference/models.md` in the repository documents every
//! mapping, option, error and price.

pub mod anthropic;
pub mod chat;
pub mod env;
pub mod openai;
pub(crate) mod options;
pub mod price;
pub mod record;
pub mod retry;
pub mod router;
pub mod sse;
pub(crate) mod transport;

pub use anthropic::AnthropicProvider;
pub use env::Env;
pub use openai::OpenAiProvider;
pub use price::Price;
pub use record::{RecordingProvider, ReplayProvider};
pub use reqwest;
pub use retry::{RetryPolicy, Sleeper};
pub use router::{Binding, Router, Target};

/// The `user-agent` of requests.
pub const USER_AGENT: &str = concat!("reins-models/", env!("CARGO_PKG_VERSION"));

/// The builder of the HTTP client adapters use unless given another: no overall timeout
/// (responses stream for as long as the call's deadline allows), a 30 s connect timeout, and no
/// redirects followed.
///
/// Redirects are refused because a redirected request carries its headers along, and the
/// `x-api-key` header of the Anthropic adapter is not one of the headers `reqwest` drops when a
/// redirect leads to another host: following a redirect could hand the credential to a server
/// the configuration never named. A provider that answers with a redirect fails the call
/// (`model_failed`, `data.reason` `redirect`, `data.location_host` the host it pointed at).
///
/// Build custom clients (proxies, timeouts, certificates) from this builder, or at least with
/// `redirect(reqwest::redirect::Policy::none())`; a client that follows redirects defeats the
/// rule above.
pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
}

/// The HTTP client adapters use unless given another, built from [`client_builder`].
pub(crate) fn default_client() -> Result<reqwest::Client, String> {
    client_builder().build().map_err(|error| error.to_string())
}

/// The examples of the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;
