//! The agent's side of the controller API (`jacquard_api`), on `ureq`.
//!
//! tend: Jacquard / Daemons / Agent

use std::time::Duration;

use jacquard_api::weft::AgentCommandResultRequest;
use jacquard_api::{Command, Desired, Latest, PREFIX, Report};

/// Connection settings for one controller.
#[derive(Debug, Clone)]
pub struct Client {
    base: String,
    machine: String,
    quick: ureq::Agent,
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .build()
        .into()
}

fn body(resp: &mut ureq::http::Response<ureq::Body>) -> String {
    resp.body_mut().read_to_string().unwrap_or_default()
}

impl Client {
    /// Talk to the controller at `base` (`http://host:port`) as `machine`.
    pub fn new(base: &str, machine: &str) -> Self {
        Self {
            base: base.trim_end_matches('/').to_owned(),
            machine: machine.to_owned(),
            quick: agent(Duration::from_secs(5)),
        }
    }

    /// The controller's base URL.
    pub fn base(&self) -> &str {
        &self.base
    }

    fn url(&self, path: &str) -> String {
        format!("{}{PREFIX}{path}", self.base)
    }

    /// Long-poll for a release newer than `since`; `None` if none arrived
    /// within `wait`.
    pub fn desired(&self, since: Option<i64>, wait: Duration) -> Result<Option<Desired>, String> {
        let url = self.url(&format!("/desired/{}", self.machine));
        let mut req = agent(wait + Duration::from_secs(30))
            .get(&url)
            .query("wait", wait.as_secs().to_string());
        if let Some(s) = since {
            req = req.query("since", s.to_string());
        }
        let mut resp = req.call().map_err(|e| format!("GET {url}: {e}"))?;
        match resp.status().as_u16() {
            200 => serde_json::from_str(&body(&mut resp))
                .map(Some)
                .map_err(|e| format!("GET {url}: bad response: {e}")),
            204 => Ok(None),
            code => Err(format!("GET {url}: HTTP {code}: {}", body(&mut resp))),
        }
    }

    /// Whether the controller is reachable and recognises us.
    pub fn ping(&self) -> Result<(), String> {
        let url = self.url("/ping");
        let mut resp = self
            .quick
            .get(&url)
            .call()
            .map_err(|e| format!("GET {url}: {e}"))?;
        match resp.status().as_u16() {
            200 => Ok(()),
            code => Err(format!("GET {url}: HTTP {code}: {}", body(&mut resp))),
        }
    }

    /// `GET /api/v1/latest`: the newest release (`None` before the first),
    /// for `jacquard drift`. Open to any tailnet identity and loopback.
    pub fn latest(&self) -> Result<Option<Latest>, String> {
        let url = self.url("/latest");
        let mut resp = agent(Duration::from_secs(30))
            .get(&url)
            .call()
            .map_err(|e| format!("GET {url}: {e}"))?;
        match resp.status().as_u16() {
            200 => serde_json::from_str(&body(&mut resp))
                .map(Some)
                .map_err(|e| format!("GET {url}: bad response: {e}")),
            204 => Ok(None),
            code => Err(format!("GET {url}: HTTP {code}: {}", body(&mut resp))),
        }
    }

    fn post<T: serde::Serialize>(&self, path: &str, value: &T) -> Result<(), String> {
        let url = self.url(path);
        let json = serde_json::to_string(value).map_err(|e| e.to_string())?;
        let mut resp = self
            .quick
            .post(&url)
            .header("Content-Type", "application/json")
            .send(json)
            .map_err(|e| format!("POST {url}: {e}"))?;
        match resp.status().as_u16() {
            200 => Ok(()),
            code => Err(format!("POST {url}: HTTP {code}: {}", body(&mut resp))),
        }
    }

    /// Send a report.
    pub fn report(&self, report: &Report) -> Result<(), String> {
        self.post("/report", report)
    }

    /// Long-poll for the next typed action; `None` if none arrived within
    /// `wait`.
    pub fn next_command(&self, wait: Duration) -> Result<Option<Command>, String> {
        let url = self.url(&format!("/commands/{}", self.machine));
        let mut resp = agent(wait + Duration::from_secs(30))
            .get(&url)
            .query("wait", wait.as_secs().to_string())
            .call()
            .map_err(|e| format!("GET {url}: {e}"))?;
        match resp.status().as_u16() {
            200 => serde_json::from_str(&body(&mut resp))
                .map(Some)
                .map_err(|e| format!("GET {url}: bad response: {e}")),
            204 => Ok(None),
            code => Err(format!("GET {url}: HTTP {code}: {}", body(&mut resp))),
        }
    }

    /// Answer typed action `id`.
    pub fn command_result(&self, id: i64, ok: bool, output: &str) -> Result<(), String> {
        let result = AgentCommandResultRequest {
            id,
            ok,
            output: output.to_owned(),
        };
        self.post(&format!("/commands/{id}/result"), &result)
    }
}
