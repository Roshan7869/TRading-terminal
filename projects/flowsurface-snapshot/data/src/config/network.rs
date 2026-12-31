use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Combined network configuration.
///
/// Both settings take effect after a restart of the application.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Network {
    pub proxy: Option<exchange::proxy::Proxy>,
    pub server_url: Option<String>,
    /// Bearer token for the market-data server.
    /// Stored in the system keychain, never persisted to JSON.
    #[serde(skip)]
    pub server_auth_token: Option<String>,
    /// Extra root certificate (PEM file) trusted for the market-data server only.
    /// `None` means the normal certificate store alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_extra_ca_file: Option<PathBuf>,
    /// Saved states from before this field existed load with the default.
    #[serde(default)]
    pub trade_fetch_mode: TradeFetchMode,
}

impl Network {
    /// Return a copy suitable for disk persistence (proxy auth stripped).
    /// Auth credentials are stored separately in the system keychain.
    pub fn for_persistence(&self) -> Self {
        Self {
            proxy: self.proxy.clone().map(|p| p.without_auth()),
            ..self.clone()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum TradeFetchMode {
    Off,
    /// The venue's own history API, where it has one (Binance, Bybit and OKX).
    #[default]
    Exchange,
    /// Remote Arrow IPC market-data server.
    Server,
}

impl std::fmt::Display for TradeFetchMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Off => write!(f, "Off"),
            Self::Exchange => write!(f, "Exchange"),
            Self::Server => write!(f, "Server"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trade_history_defaults_to_the_exchange_api() {
        assert_eq!(
            Network::default().trade_fetch_mode,
            TradeFetchMode::Exchange
        );
    }

    #[test]
    fn saved_off_still_loads_as_off() {
        let json = r#"{"proxy":null,"server_url":null,"trade_fetch_mode":{"type":"Off"}}"#;
        let network: Network = serde_json::from_str(json).expect("saved config");
        assert_eq!(network.trade_fetch_mode, TradeFetchMode::Off);
    }

    #[test]
    fn saved_state_without_trade_fetch_mode_uses_the_default() {
        let json = r#"{"proxy":null,"server_url":null}"#;
        let network: Network = serde_json::from_str(json).expect("config without the field");
        assert_eq!(network.trade_fetch_mode, TradeFetchMode::Exchange);
    }

    #[test]
    fn old_json_without_extra_ca_loads_as_none() {
        let json = r#"{"proxy":null,"server_url":"https://data.example","trade_fetch_mode":{"type":"Server"}}"#;
        let network: Network = serde_json::from_str(json).expect("old config");
        assert_eq!(network.server_extra_ca_file, None);
        assert_eq!(network.trade_fetch_mode, TradeFetchMode::Server);
    }

    #[test]
    fn for_persistence_keeps_extra_ca_file() {
        let network = Network {
            server_extra_ca_file: Some(PathBuf::from("/etc/flowsurface/ca.pem")),
            ..Network::default()
        };
        assert_eq!(
            network.for_persistence().server_extra_ca_file,
            Some(PathBuf::from("/etc/flowsurface/ca.pem"))
        );
    }

    #[test]
    fn extra_ca_path_round_trips() {
        let network = Network {
            server_extra_ca_file: Some(PathBuf::from("/etc/flowsurface/ca.pem")),
            ..Network::default()
        };
        let json = serde_json::to_string(&network).expect("serialize");
        let loaded: Network = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(loaded.server_extra_ca_file, network.server_extra_ca_file);
    }

    #[test]
    fn unset_extra_ca_is_not_written() {
        let json = serde_json::to_string(&Network::default()).expect("serialize");
        assert!(!json.contains("server_extra_ca_file"), "{json}");
    }
}
