//! `jacquard approve` and `jacquard rollback` (DESIGN.md §13.5, §14, §18):
//! typed actions sent to the controller's API. Until people have tailnet
//! identities the controller takes them from loopback only, so run them on
//! the controller.

use std::process::ExitCode;
use std::time::Duration;

use jacquard_api::{ApproveRequest, ApproveResponse, PREFIX, RollbackRequest, RollbackResponse};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::Result;

/// The controller, for every action.
#[derive(Debug, clap::Args)]
pub(crate) struct ControllerUrl {
    /// Controller base URL.
    #[arg(long, default_value = "http://127.0.0.1:7840", value_name = "URL")]
    pub(crate) controller: String,
}

/// Arguments for `jacquard approve`.
#[derive(Debug, clap::Args)]
pub(crate) struct ApproveArgs {
    /// The release.
    pub(crate) release: i64,

    /// Machines to approve [default: every pending one].
    pub(crate) machines: Vec<String>,

    #[command(flatten)]
    pub(crate) url: ControllerUrl,
}

/// Arguments for `jacquard rollback`.
#[derive(Debug, clap::Args)]
#[command(group(clap::ArgGroup::new("scope").required(true).args(["input", "release"])))]
pub(crate) struct RollbackArgs {
    /// Restore this deployments-repo input's previous pin (lock splicing),
    /// through the normal pipeline.
    #[arg(long, value_name = "INPUT")]
    pub(crate) input: Option<String>,

    /// Make this older release desired again (gated like any release).
    #[arg(long, value_name = "RELEASE")]
    pub(crate) release: Option<i64>,

    #[command(flatten)]
    pub(crate) url: ControllerUrl,
}

/// POST JSON; a non-2xx answer becomes the error text.
fn post<B: Serialize, R: DeserializeOwned>(base: &str, route: &str, body: &B) -> Result<R> {
    let url = format!("{}{PREFIX}/{route}", base.trim_end_matches('/'));
    // An input rollback evaluates and builds: give it time.
    let http: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(3 * 3600)))
        .http_status_as_error(false)
        .build()
        .into();
    let mut resp = http
        .post(&url)
        .header("Content-Type", "application/json")
        .send(serde_json::to_string(body)?)
        .map_err(|e| format!("POST {url}: {e}"))?;
    let code = resp.status().as_u16();
    let text = resp.body_mut().read_to_string().unwrap_or_default();
    if !(200..300).contains(&code) {
        let msg = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_owned))
            .unwrap_or(text);
        return Err(format!("{route}: HTTP {code}: {msg}").into());
    }
    Ok(serde_json::from_str(&text)?)
}

pub(crate) fn approve(args: &ApproveArgs) -> Result<ExitCode> {
    let r: ApproveResponse = post(
        &args.url.controller,
        "approve",
        &ApproveRequest {
            release: args.release,
            machines: args.machines.clone(),
        },
    )?;
    println!(
        "release {}: approved {}",
        args.release,
        r.approved.join(", ")
    );
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn rollback(args: &RollbackArgs) -> Result<ExitCode> {
    let r: RollbackResponse = post(
        &args.url.controller,
        "rollback",
        &RollbackRequest {
            input: args.input.clone(),
            release: args.release,
        },
    )?;
    match r.release {
        Some(id) => println!("release {id} ({})", r.outcome),
        None => println!("{}: {}", r.outcome, r.detail),
    }
    Ok(if r.release.is_some() || r.outcome == "up-to-date" {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
