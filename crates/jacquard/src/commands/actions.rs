//! `jacquard approve` and `jacquard rollback` (DESIGN.md §13.5, §14, §18):
//! the dashboard's typed actions from the command line. The controller
//! takes them from an admin login only (`--admin`), which it learns from
//! Tailscale `WhoIs`, so run them from one of your own tailnet devices.
//!
//! tend: Jacquard / CLI

use std::process::ExitCode;
use std::time::Duration;

use jacquard_api::weft::{
    DashboardApproveRequest, DashboardRollbackInputRequest, DashboardRollbackRequest,
};
use jacquard_api::{ActionResult, msg, route};
use serde::Serialize;

use super::Result;

/// The controller, for every action.
#[derive(Debug, clap::Args)]
pub(crate) struct ControllerUrl {
    /// Controller base URL, e.g. `http://vgnixmini:7840`.
    #[arg(long, value_name = "URL")]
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

    /// Put machines back on what this older release had (gated like any
    /// release; the machines named are approved by you).
    #[arg(long, value_name = "RELEASE")]
    pub(crate) release: Option<i64>,

    /// With `--release`: only this machine [default: every machine of the
    /// release].
    #[arg(
        long,
        value_name = "MACHINE",
        requires = "release",
        conflicts_with = "input"
    )]
    pub(crate) machine: Option<String>,

    #[command(flatten)]
    pub(crate) url: ControllerUrl,
}

/// POST a `Dashboard` action; a non-2xx answer becomes the error text.
fn act<B: Serialize>(base: &str, message: &str, body: &B) -> Result<ActionResult> {
    let url = format!("{}{}", base.trim_end_matches('/'), route(message));
    // The controller caps every action with its own timeout.
    let http: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(3600)))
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
        return Err(format!("{message}: HTTP {code}: {msg}").into());
    }
    Ok(serde_json::from_str(&text)?)
}

fn report(r: &ActionResult) -> ExitCode {
    match r.release {
        Some(id) => println!("release {id}: {}", r.detail),
        None => println!("{}", r.detail),
    }
    if r.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

pub(crate) fn approve(args: &ApproveArgs) -> Result<ExitCode> {
    let r = act(
        &args.url.controller,
        msg::API_V1_ACTIONS_APPROVE,
        &DashboardApproveRequest {
            release: args.release,
            machines: args.machines.clone(),
            timeout: None,
        },
    )?;
    Ok(report(&r))
}

pub(crate) fn rollback(args: &RollbackArgs) -> Result<ExitCode> {
    let r = match (&args.input, args.release) {
        (Some(input), None) => act(
            &args.url.controller,
            msg::API_V1_ACTIONS_ROLLBACK_INPUT,
            &DashboardRollbackInputRequest {
                input: input.clone(),
                timeout: None,
            },
        )?,
        (None, Some(release)) => act(
            &args.url.controller,
            msg::API_V1_ACTIONS_ROLLBACK,
            &DashboardRollbackRequest {
                release,
                machine: args.machine.clone(),
                timeout: None,
            },
        )?,
        _ => return Err("give exactly one of --input and --release".into()),
    };
    Ok(report(&r))
}
