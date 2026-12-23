//! scrapr-core: fetch web pages and return clean, cited, structured data.
//!
//! The entry point is [`Scrapr`]: build one from a [`Config`] and call
//! [`Scrapr::fetch`]. A fetch never returns an error; the outcome is the
//! [`FetchResult`], whose `status` says honestly whether real content came
//! back (`ok`) or what went wrong (`blocked`, `login_required`,
//! `not_found`, `timeout`, `error`).
//!
//! Everything fetched from the web is untrusted data. Nothing in this
//! crate interprets page content as instructions.

pub mod adapters;
pub mod browser;
pub mod cache;
pub mod config;
pub mod cookies;
pub mod crawl;
pub mod detect;
pub mod engine;
pub mod error;
pub mod extract;
pub mod guard;
pub mod http;
pub mod login;
pub mod page;
pub mod pdf;
pub mod procguard;
pub mod profile;
pub mod rate;
pub mod result;
mod sqlite;
pub mod swarm;
pub mod sysenv;

pub use config::{Config, Paths};
pub use crawl::{CrawlOptions, CrawlPage, CrawlResult, CrawlStats, Scope};
pub use engine::{FetchOptions, Mode, Scrapr, parse_target_url};
pub use error::{Result, ScraprError};
pub use extract::{Selection, SelectorSpec};
pub use login::{LoginCheck, LoginState, Site, known_site_names, resolve_site};
pub use result::{AdapterKind, FetchResult, Link, Method, Status, ViewedAs};
pub use swarm::{Swarm, SwarmOptions};
