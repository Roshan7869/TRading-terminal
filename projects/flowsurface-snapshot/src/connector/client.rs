use exchange::adapter::{AdapterError, FetchError, MarketKind};
use exchange::unit::price::Price;
use exchange::unit::qty::{QtyNormalization, RawQtyUnit, SizeUnit, volume_size_unit};
use exchange::{TickerInfo, Trade, UnixMs};

use arrow_array::{Array, BooleanArray, Float64Array, Int64Array, RecordBatch};
use arrow_ipc::reader::StreamReader;

use exchange::adapter::{AdapterHandles, Venue};
use exchange::proxy::Proxy;

use std::path::Path;

#[derive(Clone)]
pub struct DataSources {
    pub api_http: reqwest::Client,
    pub exchange: AdapterHandles,
    pub server: Option<ServerClient>,
}

impl DataSources {
    /// Build HTTP clients, spawn exchange adapter handles, and optionally
    /// create a market-data server client from the persisted configuration.
    pub fn new(network: &data::Network) -> Self {
        let proxy = network.proxy.as_ref();

        let exchange_http = http_client("exchange", proxy, |builder| builder);
        let server_http = http_client("server", proxy, |builder| {
            add_extra_ca(builder, network.server_extra_ca_file.as_deref())
        });
        let api_http = http_client("flowsurface api", proxy, |builder| {
            builder
                .user_agent(concat!(
                    env!("CARGO_PKG_NAME"),
                    "/",
                    env!("CARGO_PKG_VERSION")
                ))
                .redirect(reqwest::redirect::Policy::none())
        });

        let server = ServerClient::from_mode(&server_http, network);
        let exchange = AdapterHandles::spawn_venues(&exchange_http, Venue::ALL, proxy);

        Self {
            exchange,
            server,
            api_http,
        }
    }
}

/// The same kind of client the exchange adapters use, for REST calls made
/// outside them (market scan and options).
pub fn exchange_http_client(proxy: Option<&Proxy>) -> reqwest::Client {
    http_client("market intel", proxy, |builder| builder)
}

/// Adds the certificates from an extra CA file as roots, for the server client only.
///
/// A missing, unreadable or unusable file is logged and the builder is returned
/// unchanged, so the client stays strict.
fn add_extra_ca(builder: reqwest::ClientBuilder, path: Option<&Path>) -> reqwest::ClientBuilder {
    let Some(path) = path.filter(|path| !path.as_os_str().is_empty()) else {
        return builder;
    };
    let Some(certs) = load_extra_roots(path) else {
        return builder;
    };

    // http_client panics when the build fails, so try the roots on a throw-away client first.
    let probe = certs
        .iter()
        .cloned()
        .fold(reqwest::Client::builder(), |probe, cert| {
            probe.add_root_certificate(cert)
        });
    if let Err(error) = probe.build() {
        log::error!(
            "extra CA file {} cannot be used as a root certificate: {error}",
            path.display()
        );
        return builder;
    }

    certs
        .into_iter()
        .fold(builder, |builder, cert| builder.add_root_certificate(cert))
}

/// Reads every certificate from a PEM file. Logs and returns `None` when the
/// file cannot be read or holds no certificate.
fn load_extra_roots(path: &Path) -> Option<Vec<reqwest::Certificate>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            log::error!("cannot read extra CA file {}: {error}", path.display());
            return None;
        }
    };

    match reqwest::Certificate::from_pem_bundle(&bytes) {
        Ok(certs) if !certs.is_empty() => Some(certs),
        Ok(_) => {
            log::error!(
                "extra CA file {} holds no usable certificate",
                path.display()
            );
            None
        }
        Err(error) => {
            log::error!(
                "extra CA file {} is not a usable PEM certificate: {error}",
                path.display()
            );
            None
        }
    }
}

/// What to tell the user when an error, or any error in its source chain, is
/// about the server's certificate. `None` for any other error.
fn certificate_refusal(error: &(dyn std::error::Error + 'static)) -> Option<&'static str> {
    let mut mentioned = false;
    let mut current = Some(error);
    while let Some(err) = current {
        let text = err.to_string();
        if text.contains("CaUsedAsEndEntity") {
            // `openssl req -x509` makes such a certificate by default. Adding
            // its file does not help, so the advice is different.
            return Some(
                "Data server certificate refused: it is marked as a certificate authority. Create one with basicConstraints=CA:FALSE.",
            );
        }
        mentioned |= text.to_lowercase().contains("certificate");
        current = err.source();
    }
    mentioned.then_some(
        "Data server certificate not trusted. Add its certificate file in Network settings.",
    )
}

/// Build a proxy-aware HTTP client with the timeouts shared by every transport.
///
/// `name` labels the failure logs and the panic message.
///
/// # Panics
///
/// Panics if `reqwest::Client::builder().build()` fails.
fn http_client(
    name: &str,
    proxy_cfg: Option<&Proxy>,
    configure: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
) -> reqwest::Client {
    let builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .connect_timeout(std::time::Duration::from_secs(10));

    exchange::adapter::proxy::try_apply_proxy(configure(builder), proxy_cfg)
        .build()
        .unwrap_or_else(|e| {
            log::error!(
                "Fatal: failed to build {name} HTTP client - TLS backend missing, \
                 resource exhaustion, or invalid proxy config?\n  {e}"
            );
            panic!("Failed to build {name} HTTP client: {e}");
        })
}

impl std::fmt::Debug for DataSources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DataSources")
            .field("exchange", &"…")
            .field("server", &self.server.as_ref().map(|_| "…"))
            .finish()
    }
}

/// A handle to a remote market-data HTTP server.
///
/// The server is expected to expose a `GET /trades.arrow` endpoint that
/// returns Arrow IPC streams of trade data.  Query parameters:
/// `venue`, `market`, `symbol`, `from`, `limit`.
#[derive(Debug, Clone)]
pub struct ServerClient {
    base_url: String,
    client: reqwest::Client,
    auth_token: Option<String>,
}

impl ServerClient {
    /// Create a new client targeting the given base URL
    /// (e.g. `http://127.0.0.1:8080`).
    ///
    /// The `client` is a shared `reqwest::Client` that carries the
    /// application-wide proxy and TLS configuration — it is **not** owned
    /// by this struct.
    ///
    /// An optional bearer token is sent as
    /// `Authorization: Bearer <token>` on every request.
    /// Trailing slashes are stripped. Returns `None` if the URL is empty
    /// or invalid.
    fn new(base_url: &str, auth_token: Option<String>, client: reqwest::Client) -> Option<Self> {
        let trimmed = base_url.trim().trim_end_matches('/');

        if trimmed.is_empty() {
            return None;
        }

        let _ = trimmed
            .parse::<url::Url>()
            .map_err(|e| log::warn!("Invalid server base URL '{trimmed}': {e}"))
            .ok()?;

        Some(Self {
            base_url: trimmed.to_string(),
            client,
            auth_token,
        })
    }

    /// Base URL of the market-data server.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The shared `reqwest::Client` carrying proxy & TLS settings.
    fn http_client(&self) -> &reqwest::Client {
        &self.client
    }

    /// Optional bearer token sent as `Authorization: Bearer <token>`.
    fn auth_token(&self) -> Option<&str> {
        self.auth_token.as_deref()
    }

    /// Build a [`ServerClient`] from the shared HTTP client and the current
    /// network configuration.
    ///
    /// Returns `None` when the mode is not [`TradeFetchMode::Server`] or the
    /// URL is empty/invalid.
    fn from_mode(http_client: &reqwest::Client, network: &data::Network) -> Option<Self> {
        match &network.trade_fetch_mode {
            data::TradeFetchMode::Server => {
                let url = network.server_url.as_deref()?;
                Self::new(url, network.server_auth_token.clone(), http_client.clone())
            }
            _ => None,
        }
    }

    /// Fetch trades from the server's **Arrow IPC** endpoint (`/trades.arrow`).
    pub async fn fetch_trades_arrow(
        &self,
        ticker_info: TickerInfo,
        from: UnixMs,
        to: UnixMs,
        limit: usize,
    ) -> Result<ParsedArrowBatch, AdapterError> {
        let (venue, market) = {
            let exchange = ticker_info.exchange();

            let venue = exchange.venue().to_string().to_lowercase();
            let market = exchange.market_type().to_string().to_lowercase();

            (venue, market)
        };
        let symbol = if let Some(display_symbol) = ticker_info.ticker.display_symbol() {
            display_symbol.to_lowercase()
        } else {
            ticker_info.ticker.to_string().to_lowercase()
        };

        let url = format!("{}/trades.arrow", self.base_url());

        log::debug!(
            "Querying server (arrow): {url} | venue={venue} market={market} symbol={symbol} from={from} to={to} limit={limit}",
        );

        let mut request = self
            .http_client()
            .get(&url)
            .query(&[
                ("venue", venue.as_str()),
                ("market", market.as_str()),
                ("symbol", symbol.as_str()),
            ])
            .query(&[("from", from.as_u64().to_string())])
            .query(&[("to", to.as_u64().to_string())])
            .query(&[("limit", limit.to_string())]);

        if let Some(token) = self.auth_token() {
            request = request.header("Authorization", &format!("Bearer {token}"));
        }

        let response = request.send().await.map_err(|e| {
            log::warn!("Server arrow request failed: {e}");
            if e.is_timeout() {
                return AdapterError::FetchError(FetchError::timeout(
                    "Server arrow request failed: timed out".into(),
                ));
            }
            if e.is_connect()
                && let Some(advice) = certificate_refusal(&e)
            {
                log::error!("{advice} (server {})", self.base_url());
                return AdapterError::FetchError(FetchError::new(
                    "server certificate refused".to_string(),
                    advice,
                ));
            }
            AdapterError::FetchError(FetchError::new(
                "server arrow request failed".to_string(),
                "Market data source error. Check logs for details.",
            ))
        })?;

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            log::warn!("Server returned {status}: {body}");
            return Err(AdapterError::http_status_failed(
                status,
                format!("server (arrow): {body}"),
            ));
        }

        if let Some(content_type) = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            && content_type != "application/vnd.apache.arrow.stream"
        {
            log::warn!(
                "Server returned unexpected Content-Type '{content_type}', \
                     expected 'application/vnd.apache.arrow.stream'"
            );
        }

        let bytes = response.bytes().await.map_err(|e| {
            log::warn!("Failed to read arrow response body: {e}");
            if e.is_timeout() {
                return AdapterError::FetchError(FetchError::timeout(
                    "Failed to read arrow response body: timed out".into(),
                ));
            }
            AdapterError::ParseError(format!("server (arrow): {e}"))
        })?;

        parse_arrow_trades(bytes, &ticker_info, from, to)
    }
}

/// Expected Arrow column names in the IPC stream.
const ARROW_TS_COL: &str = "ts";
const ARROW_PRICE_COL: &str = "price";
const ARROW_QTY_COL: &str = "qty";
const ARROW_IS_SELL_COL: &str = "is_sell";

/// Resolved column indices for the four required Arrow fields.
struct TradeColumns {
    ts: usize,
    price: usize,
    qty: usize,
    is_sell: usize,
}

/// Validate the Arrow stream schema up-front: resolve column indices by
/// name, verify the expected Arrow data types, and fail fast on any
/// mismatch before a single row is parsed.
fn validate_arrow_schema(schema: &arrow_schema::Schema) -> Result<TradeColumns, AdapterError> {
    use arrow_schema::DataType;

    let index_of = |name: &str| {
        schema.index_of(name).map_err(|_| {
            AdapterError::ParseError(format!(
                "Arrow stream schema missing required column '{name}'"
            ))
        })
    };

    let cols = TradeColumns {
        ts: index_of(ARROW_TS_COL)?,
        price: index_of(ARROW_PRICE_COL)?,
        qty: index_of(ARROW_QTY_COL)?,
        is_sell: index_of(ARROW_IS_SELL_COL)?,
    };

    let check_type = |idx: usize, name: &str, expected: &DataType| -> Result<(), AdapterError> {
        let field = schema.field(idx);
        if field.data_type() != expected {
            return Err(AdapterError::ParseError(format!(
                "Arrow stream schema column '{name}': expected {expected:?}, got {:?}",
                field.data_type()
            )));
        }
        Ok(())
    };

    check_type(cols.ts, ARROW_TS_COL, &DataType::Int64)?;
    check_type(cols.price, ARROW_PRICE_COL, &DataType::Float64)?;
    check_type(cols.qty, ARROW_QTY_COL, &DataType::Float64)?;
    check_type(cols.is_sell, ARROW_IS_SELL_COL, &DataType::Boolean)?;

    Ok(cols)
}

/// Result of parsing an Arrow IPC trade stream.
///
/// Separates displayable trades from stream-level metadata so the
/// paging loop can distinguish "server returned rows but all were
/// null-filtered" from "server genuinely had no data for this range."
#[derive(Debug)]
pub struct ParsedArrowBatch {
    /// Valid, non-null trades ready for display.
    pub trades: Vec<Trade>,
    /// Total rows received across all batches in the stream.
    pub raw_row_count: usize,
    /// Latest non-null `ts` seen across *all* rows (including rows
    /// filtered out due to nulls in other columns).  Used for cursor
    /// advancement in the paging loop.
    pub last_ts: Option<UnixMs>,
}

/// Parse raw Arrow IPC stream bytes into a [`ParsedArrowBatch`].
///
/// Expects the Arrow IPC streaming format. The four required columns
/// (`ts`, `price`, `qty`, `is_sell`) are looked up by name. Column order
/// is not significant and extra columns are silently ignored.
fn parse_arrow_trades(
    data: bytes::Bytes,
    ticker_info: &TickerInfo,
    from: UnixMs,
    to: UnixMs,
) -> Result<ParsedArrowBatch, AdapterError> {
    let reader = StreamReader::try_new(std::io::Cursor::new(data), None)
        .map_err(|e| AdapterError::ParseError(format!("arrow stream open: {e}")))?;

    // Resolve column positions by name and validate types once up-front.
    let cols = validate_arrow_schema(&reader.schema())?;

    let market_kind = ticker_info.exchange().market_type();
    let raw_qty_unit = match market_kind {
        MarketKind::InversePerps => RawQtyUnit::Quote,
        MarketKind::Spot | MarketKind::LinearPerps => RawQtyUnit::Base,
    };

    let size_in_quote_ccy = volume_size_unit() == SizeUnit::Quote;
    let qty_norm =
        QtyNormalization::with_raw_qty_unit(size_in_quote_ccy, *ticker_info, raw_qty_unit);

    let mut trades = Vec::new();
    let mut raw_row_count: usize = 0;
    let mut last_ts: Option<UnixMs> = None;
    let mut skipped_total: u64 = 0;

    for result in reader {
        let batch: RecordBatch =
            result.map_err(|e| AdapterError::ParseError(format!("arrow batch: {e}")))?;

        raw_row_count += batch.num_rows();

        let ts_col = batch
            .column(cols.ts)
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or_else(|| {
                AdapterError::ParseError(format!("column '{ARROW_TS_COL}' is not Int64"))
            })?;
        let price_col = batch
            .column(cols.price)
            .as_any()
            .downcast_ref::<Float64Array>()
            .ok_or_else(|| {
                AdapterError::ParseError(format!("column '{ARROW_PRICE_COL}' is not Float64"))
            })?;
        let qty_col = batch
            .column(cols.qty)
            .as_any()
            .downcast_ref::<Float64Array>()
            .ok_or_else(|| {
                AdapterError::ParseError(format!("column '{ARROW_QTY_COL}' is not Float64"))
            })?;
        let is_sell_col = batch
            .column(cols.is_sell)
            .as_any()
            .downcast_ref::<BooleanArray>()
            .ok_or_else(|| {
                AdapterError::ParseError(format!("column '{ARROW_IS_SELL_COL}' is not Boolean"))
            })?;

        let has_nulls = ts_col.null_count() > 0
            || price_col.null_count() > 0
            || qty_col.null_count() > 0
            || is_sell_col.null_count() > 0;

        if has_nulls {
            let mut skipped_in_batch: u64 = 0;

            for i in 0..batch.num_rows() {
                // Track the latest non-null ts across *all* rows for
                // cursor advancement, even if the row is filtered out.
                if !ts_col.is_null(i) {
                    let ts = ts_col.value(i).max(0) as u64;
                    let candidate = UnixMs::new(ts);
                    last_ts = Some(last_ts.map_or(candidate, |prev| prev.max(candidate)));
                }

                if ts_col.is_null(i)
                    || price_col.is_null(i)
                    || qty_col.is_null(i)
                    || is_sell_col.is_null(i)
                {
                    skipped_in_batch += 1;
                    continue;
                }
                let ts = ts_col.value(i).max(0) as u64;
                trades.push(Trade::native(
                    UnixMs::new(ts),
                    is_sell_col.value(i),
                    Price::from_f64(price_col.value(i)),
                    qty_norm.normalize_qty(qty_col.value(i), price_col.value(i)),
                ));
            }

            skipped_total += skipped_in_batch;
        } else {
            for i in 0..batch.num_rows() {
                let ts = ts_col.value(i).max(0) as u64;
                trades.push(Trade::native(
                    UnixMs::new(ts),
                    is_sell_col.value(i),
                    Price::from_f64(price_col.value(i)),
                    qty_norm.normalize_qty(qty_col.value(i), price_col.value(i)),
                ));
            }
        }
    }

    last_ts = last_ts.max(trades.last().map(|trade| trade.time));

    if skipped_total > 0 {
        log::warn!(
            "Arrow stream for {} ({}): skipped {skipped_total} of {raw_row_count} row(s) with nulls in required fields",
            ticker_info.ticker,
            ticker_info.exchange(),
        );
    }

    if trades.is_empty() {
        log::info!(
            "Arrow stream contained no valid trades for {} ({}) in range [{from}, {to}) (raw rows: {raw_row_count})",
            ticker_info.ticker,
            ticker_info.exchange(),
        );
    }

    Ok(ParsedArrowBatch {
        trades,
        raw_row_count,
        last_ts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A self-signed test CA certificate (PEM). It is not used for any real connection.
    const TEST_CA_PEM: &str = r#"
-----BEGIN CERTIFICATE-----
MIIBkTCCATegAwIBAgIUCWT7Z/xOZ6W5HaNmliD1PPoHQggwCgYIKoZIzj0EAwIw
HjEcMBoGA1UEAwwTZmxvd3N1cmZhY2UtdGVzdC1jYTAeFw0yNjEyMzEwMzQ4Mjla
Fw0yNzAxMzAwMzQ4MjlaMB4xHDAaBgNVBAMME2Zsb3dzdXJmYWNlLXRlc3QtY2Ew
WTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAARR42ms70WYvywTPe+1h+Hfltji+SSH
g+pVSGX5j6XKhNgZScSbh8M/azU+A91rPLoN0lEM3nRzn9Y9iRpEvo5eo1MwUTAd
BgNVHQ4EFgQUFRw/jo2jjBOa/RSB+t4LZF+AIsUwHwYDVR0jBBgwFoAUFRw/jo2j
jBOa/RSB+t4LZF+AIsUwDwYDVR0TAQH/BAUwAwEB/zAKBggqhkjOPQQDAgNIADBF
AiEAzQx8Jy2ODAb3jHYubSv2nQzuqLWILzcTPkmEHToPqvYCIC5OwCDfEUxHAOmr
wAKZjT+pUqwYP9dzduMleXm2qRHL
-----END CERTIFICATE-----
"#;

    fn write_temp(name: &str, contents: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "flowsurface-extra-ca-{}-{name}.pem",
            std::process::id()
        ));
        std::fs::write(&path, contents).expect("write temp file");
        path
    }

    #[test]
    fn extra_ca_missing_file_is_unusable() {
        let path = std::env::temp_dir().join("flowsurface-no-such-ca-file.pem");
        assert!(load_extra_roots(&path).is_none());
        assert!(
            add_extra_ca(reqwest::Client::builder(), Some(&path))
                .build()
                .is_ok()
        );
    }

    #[test]
    fn extra_ca_non_pem_file_is_unusable() {
        let path = write_temp("not-pem", b"this is not a certificate\n");
        assert!(load_extra_roots(&path).is_none());
        assert!(
            add_extra_ca(reqwest::Client::builder(), Some(&path))
                .build()
                .is_ok()
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn extra_ca_valid_pem_is_added() {
        let path = write_temp("valid", TEST_CA_PEM.as_bytes());
        let certs = load_extra_roots(&path).expect("valid PEM certificate");
        assert_eq!(certs.len(), 1);
        assert!(
            add_extra_ca(reqwest::Client::builder(), Some(&path))
                .build()
                .is_ok()
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn extra_ca_none_or_empty_path_changes_nothing() {
        assert!(
            add_extra_ca(reqwest::Client::builder(), None)
                .build()
                .is_ok()
        );
        assert!(
            add_extra_ca(reqwest::Client::builder(), Some(Path::new("")))
                .build()
                .is_ok()
        );
    }

    #[test]
    fn certificate_text_is_found_in_source_chain() {
        let error = std::io::Error::other("invalid peer certificate: UnknownIssuer");
        assert!(certificate_refusal(&error).is_some_and(|text| text.contains("not trusted")));
        let marked_ca =
            std::io::Error::other("invalid peer certificate: Other(OtherError(CaUsedAsEndEntity))");
        assert!(certificate_refusal(&marked_ca).is_some_and(|text| text.contains("CA:FALSE")));
        let other = std::io::Error::other("connection refused");
        assert!(certificate_refusal(&other).is_none());
    }
}
