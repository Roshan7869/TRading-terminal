//! Public options-chain data (Deribit).

use crate::UnixMs;
use crate::adapter::AdapterError;
use crate::serde_util::value_as_f64;

use chrono::NaiveDate;
use serde_json::Value;

/// One listed option. Missing venue values stay `None`.
#[derive(Debug, Clone, PartialEq)]
pub struct OptionQuote {
    pub instrument: String,
    pub expiry: UnixMs,
    pub strike: f64,
    pub is_call: bool,
    /// Open interest in base coin.
    pub open_interest: f64,
    /// Mark implied volatility as a fraction (0.55 = 55%).
    pub mark_iv: Option<f64>,
    /// Underlying (matching future/forward) price in USD.
    pub underlying_price: Option<f64>,
}

const DERIBIT_PUBLIC_API: &str = "https://www.deribit.com/api/v2/public";

/// Deribit options are coin-settled with one coin per contract only for
/// BTC and ETH, so other currencies are refused.
fn validate_currency(currency: &str) -> Result<(), AdapterError> {
    match currency {
        "BTC" | "ETH" => Ok(()),
        other => Err(AdapterError::InvalidRequest(format!(
            "Deribit options are supported for BTC and ETH only, not {other}"
        ))),
    }
}

/// Fetches every listed option for `currency` (`BTC` or `ETH`).
pub async fn fetch_deribit_options(
    client: &reqwest::Client,
    currency: &str,
) -> Result<Vec<OptionQuote>, AdapterError> {
    validate_currency(currency)?;

    let url = format!(
        "{DERIBIT_PUBLIC_API}/get_book_summary_by_currency?currency={currency}&kind=option"
    );
    let method = reqwest::Method::GET;
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|error| AdapterError::request_failed(&method, &url, error))?;

    let status = response.status();
    if !status.is_success() {
        return Err(AdapterError::http_status_failed(
            status,
            format!("HTTP {status} for {url}"),
        ));
    }

    let body = response
        .json::<Value>()
        .await
        .map_err(|error| AdapterError::request_failed(&method, &url, error))?;
    parse_deribit_book_summary(&body)
}

/// Parses a `get_book_summary_by_currency` JSON-RPC response.
///
/// `mark_iv` is reported in percent and is divided by 100. `open_interest`
/// is in base coin. Entries whose name does not parse, or that lack an
/// open interest, are skipped and counted in a log line.
pub fn parse_deribit_book_summary(value: &Value) -> Result<Vec<OptionQuote>, AdapterError> {
    if let Some(error) = value.get("error") {
        let code = value_as_f64(&error["code"]).unwrap_or(f64::NAN);
        let message = error["message"].as_str().unwrap_or("no message");
        return Err(AdapterError::ParseError(format!(
            "Deribit error {code}: {message}"
        )));
    }

    let items = value["result"].as_array().ok_or_else(|| {
        AdapterError::ParseError("Deribit book summary has no result array".into())
    })?;

    let mut quotes = Vec::with_capacity(items.len());
    let mut skipped = 0usize;
    for item in items {
        match parse_option_item(item) {
            Some(quote) => quotes.push(quote),
            None => skipped += 1,
        }
    }

    if skipped > 0 {
        log::warn!(
            "Deribit book summary: skipped {skipped} of {} options (unparsable name or missing open interest)",
            items.len()
        );
    }

    Ok(quotes)
}

fn parse_option_item(item: &Value) -> Option<OptionQuote> {
    let name = item["instrument_name"].as_str()?;
    let (expiry, strike, is_call) = parse_instrument_name(name)?;

    let open_interest =
        value_as_f64(&item["open_interest"]).filter(|oi| oi.is_finite() && *oi >= 0.0)?;
    let mark_iv = value_as_f64(&item["mark_iv"])
        .filter(|iv| iv.is_finite() && *iv > 0.0)
        .map(|percent| percent / 100.0);
    let underlying_price =
        value_as_f64(&item["underlying_price"]).filter(|p| p.is_finite() && *p > 0.0);

    Some(OptionQuote {
        instrument: name.to_owned(),
        expiry,
        strike,
        is_call,
        open_interest,
        mark_iv,
        underlying_price,
    })
}

/// Parses `{UNDERLYING}-{D|DD}{MMM}{YY}-{STRIKE}-{C|P}`, for example
/// `BTC-27DEC24-100000-C`. Strikes may use `d` as the decimal point
/// (`XRP_USDC-30JUN23-0d5-C`). Expiry is 08:00 UTC on the given date.
fn parse_instrument_name(name: &str) -> Option<(UnixMs, f64, bool)> {
    let parts: Vec<&str> = name.split('-').collect();
    let (date, strike, kind) = match parts.as_slice() {
        [_, date, strike, kind] => (*date, *strike, *kind),
        _ => return None,
    };

    let is_call = match kind {
        "C" => true,
        "P" => false,
        _ => return None,
    };

    Some((parse_expiry(date)?, parse_strike(strike)?, is_call))
}

fn parse_expiry(date: &str) -> Option<UnixMs> {
    if !date.is_ascii() {
        return None;
    }
    let day_len = date.find(|c: char| !c.is_ascii_digit())?;
    if !(1..=2).contains(&day_len) {
        return None;
    }
    let day: u32 = date[..day_len].parse().ok()?;

    let rest = &date[day_len..];
    if rest.len() != 5 || !rest[3..].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let month = match &rest[..3] {
        "JAN" => 1,
        "FEB" => 2,
        "MAR" => 3,
        "APR" => 4,
        "MAY" => 5,
        "JUN" => 6,
        "JUL" => 7,
        "AUG" => 8,
        "SEP" => 9,
        "OCT" => 10,
        "NOV" => 11,
        "DEC" => 12,
        _ => return None,
    };
    let year: i32 = rest[3..].parse().ok()?;

    let expiry = NaiveDate::from_ymd_opt(2000 + year, month, day)?
        .and_hms_opt(8, 0, 0)?
        .and_utc()
        .timestamp_millis();
    u64::try_from(expiry).ok().map(UnixMs::from)
}

fn parse_strike(strike: &str) -> Option<f64> {
    let decimals = strike.bytes().filter(|&b| b == b'd').count();
    let well_formed = !strike.is_empty()
        && decimals <= 1
        && strike.bytes().all(|b| b.is_ascii_digit() || b == b'd');
    if !well_formed {
        return None;
    }

    strike
        .replace('d', ".")
        .parse::<f64>()
        .ok()
        .filter(|s| s.is_finite() && *s > 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // 2024-12-27 08:00 UTC and 2025-01-03 08:00 UTC, in milliseconds.
    const EXPIRY_27DEC24: u64 = 1_735_286_400_000;
    const EXPIRY_3JAN25: u64 = 1_735_891_200_000;

    fn summary() -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": 2515,
            "result": [
                {
                    "instrument_name": "BTC-27DEC24-100000-C",
                    "base_currency": "BTC",
                    "quote_currency": "USD",
                    "open_interest": 123.45,
                    "mark_iv": 55.2,
                    "underlying_price": 94000.5,
                    "mark_price": 0.0123,
                    "estimated_delivery_price": 94000.5
                },
                {
                    "instrument_name": "BTC-3JAN25-92000-P",
                    "open_interest": "10.0",
                    "mark_iv": 60.1,
                    "underlying_price": 94000.5
                },
                {
                    "instrument_name": "BTC-3JAN25-94000d5-C",
                    "open_interest": 0.0,
                    "mark_iv": 0,
                    "underlying_price": 0
                },
                {
                    "instrument_name": "BTC-32DEC24-100000-C",
                    "open_interest": 1.0,
                    "mark_iv": 50.0,
                    "underlying_price": 94000.5
                },
                {
                    "instrument_name": "BTC-27DEC24-abc-C",
                    "open_interest": 1.0
                },
                {
                    "instrument_name": "BTC-27DEC24-100000-X",
                    "open_interest": 1.0
                },
                {
                    "instrument_name": "BTC-27DEC24-100000-C",
                    "mark_iv": 40.0
                }
            ]
        })
    }

    #[test]
    fn parses_realistic_book_summary_and_skips_unparsable_entries() {
        let quotes = parse_deribit_book_summary(&summary()).unwrap();
        assert_eq!(
            quotes.len(),
            3,
            "invalid day, bad strike, bad kind and missing OI are skipped"
        );

        let call = &quotes[0];
        assert_eq!(call.instrument, "BTC-27DEC24-100000-C");
        assert_eq!(call.expiry, UnixMs::from(EXPIRY_27DEC24));
        assert_eq!(call.strike, 100_000.0);
        assert!(call.is_call);
        assert_eq!(call.open_interest, 123.45);
        assert_eq!(call.underlying_price, Some(94_000.5));
    }

    #[test]
    fn mark_iv_is_percent_scaled_to_fraction() {
        let quotes = parse_deribit_book_summary(&summary()).unwrap();
        let call = &quotes[0];
        assert!((call.mark_iv.unwrap() - 0.552).abs() < 1e-12);

        let put = &quotes[1];
        assert!(!put.is_call);
        assert!((put.mark_iv.unwrap() - 0.601).abs() < 1e-12);
        assert_eq!(put.open_interest, 10.0, "string open interest is accepted");
        assert_eq!(put.expiry, UnixMs::from(EXPIRY_3JAN25), "single-digit day");
    }

    #[test]
    fn zero_iv_and_zero_underlying_become_none_not_zero() {
        let quotes = parse_deribit_book_summary(&summary()).unwrap();
        let zero = &quotes[2];
        assert_eq!(zero.mark_iv, None);
        assert_eq!(zero.underlying_price, None);
        assert_eq!(
            zero.open_interest, 0.0,
            "zero open interest is a real value"
        );
        assert_eq!(
            zero.strike, 94_000.5,
            "decimal strike written with d separator"
        );
    }

    #[test]
    fn decimal_strike_with_d_separator_is_supported() {
        let (expiry, strike, is_call) = parse_instrument_name("XRP_USDC-30JUN23-0d5-C").unwrap();
        assert_eq!(strike, 0.5);
        assert!(is_call);
        // 2023-06-30 08:00 UTC
        assert_eq!(expiry.as_u64(), 1_688_112_000_000);
    }

    #[test]
    fn invalid_instrument_names_are_rejected() {
        for name in [
            "BTC-27DEC24-100000",
            "BTC-27DEC24-100000-Q",
            "BTC-27XXX24-100000-C",
            "BTC-27DEC-100000-C",
            "BTC-127DEC24-100000-C",
            "BTC-27DEC24-0-C",
            "BTC-27DEC24--1-C",
            "BTC-27DEC24-1d2d3-C",
            "BTC-27DEC24-100000-C-EXTRA",
            "BTC-27DEC24-١٠٠-C",
        ] {
            assert!(
                parse_instrument_name(name).is_none(),
                "{name} should not parse"
            );
        }
    }

    #[test]
    fn expiry_is_0800_utc() {
        let (expiry, _, _) = parse_instrument_name("BTC-3JAN25-92000-P").unwrap();
        assert_eq!(expiry.as_u64() % 86_400_000, 8 * 3_600_000);
    }

    #[test]
    fn rpc_error_is_reported_as_parse_error() {
        let body = json!({"jsonrpc": "2.0", "id": 1, "error": {"code": 10001, "message": "too many requests"}});
        match parse_deribit_book_summary(&body).unwrap_err() {
            AdapterError::ParseError(msg) => {
                assert!(msg.contains("10001") && msg.contains("too many requests"));
            }
            other => panic!("unexpected error {other:?}"),
        }
    }

    #[test]
    fn missing_result_array_is_rejected() {
        let err = parse_deribit_book_summary(&json!({"jsonrpc": "2.0", "id": 1})).unwrap_err();
        assert!(matches!(err, AdapterError::ParseError(_)));
        let err = parse_deribit_book_summary(&json!({"result": {}})).unwrap_err();
        assert!(matches!(err, AdapterError::ParseError(_)));
    }

    #[test]
    fn empty_result_is_ok() {
        assert!(
            parse_deribit_book_summary(&json!({"result": []}))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn only_btc_and_eth_are_accepted() {
        assert!(validate_currency("BTC").is_ok());
        assert!(validate_currency("ETH").is_ok());
        for coin in ["SOL", "XRP", "btc", ""] {
            assert!(
                matches!(
                    validate_currency(coin),
                    Err(AdapterError::InvalidRequest(_))
                ),
                "{coin} should be refused"
            );
        }
    }

    #[tokio::test]
    async fn unsupported_currency_fails_before_any_request() {
        let client = reqwest::Client::new();
        let err = fetch_deribit_options(&client, "SOL").await.unwrap_err();
        assert!(matches!(err, AdapterError::InvalidRequest(_)));
    }
}
