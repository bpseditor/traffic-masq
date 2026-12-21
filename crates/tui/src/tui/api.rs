//! Client-only API surface used by the terminal UI.

/// Explain a reply the caller did not expect, without printing its payload.
pub(crate) fn describe(response: &model::Response) -> String {
    use model::Response as Reply;
    match response {
        Reply::Error { message } => message.clone(),
        Reply::RouterError { detail } => super::router::describe_router_error(detail),
        Reply::VpnError { detail } => super::vpn::describe_vpn_error(detail),
        Reply::DhcpClientError { detail } => detail.to_string(),
        Reply::RouterProvisioningError { detail } => detail.to_string(),
        Reply::WifiError { detail } => detail.to_string(),
        Reply::WifiClientProfileError { detail } => detail.to_string(),
        Reply::WifiClientError { detail } => detail.to_string(),
        _ => "the daemon sent an unexpected reply; it may be a different version".into(),
    }
}

pub(crate) fn describe_result(result: &anyhow::Result<model::Response>) -> String {
    match result {
        Ok(response) => describe(response),
        Err(error) => error.to_string(),
    }
}

pub(crate) mod client {
    pub(crate) use traffic_masq_api_client::{ClientAuthentication, ControlApiClient as ApiClient};
}

pub(crate) mod model {
    pub(crate) use traffic_masq_protocol::*;

    pub(crate) type Request = traffic_masq_protocol::ControlRequest;
    pub(crate) type Response = traffic_masq_protocol::ControlResponse;
}
