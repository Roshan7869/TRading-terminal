# Privacy Policy

Flowsurface does not include telemetry, analytics, advertising, or user accounts, and does not transfer information to other networked systems unless needed to fetch data from data providers or requested by the user.

Flowsurface connects to the third-party data providers enabled in its provider list (all supported providers are enabled by default and can be disabled). These providers receive the requested data type and identifiers, along with the user's IP address and request metadata. Requests go to a supported provider or to a data server configured by the user, which also receives the optional bearer token. Connections to user-configured data servers check the TLS certificate like any other connection. A self-signed server works only when you add its certificate file in the network settings, and that file is trusted for the data server only.

Optional networked features are:

- **Anthropic Claude API (Assistant drawer)**: "Find sources" runs locally on this computer and sends nothing over the network. "Ask Claude" is opt-in and uses a **two-press consent flow**: the first press displays the exact list of local documents (and live chart/journal context) that would be sent; the second press sends only that approved list and the user's question to the Anthropic Claude API. Each approval covers that single request only. The Claude API key is stored in the system keychain (`flowsurface.anthropic` / `api-key`) and is sent only to Anthropic when authenticating an approved request.
- **Deribit public options (`https://www.deribit.com/api/v2/public`)**: optional public market-data endpoint (`get_book_summary_by_currency`, `BTC` and `ETH` options only) used by the market intelligence / options views. No account credentials or API keys are sent; Deribit receives the user's IP address and standard HTTP request metadata.
- **Indicator catalog (`https://api.flowsurface.com`)**: contacted only when the user opens the catalog browser. Installing content manually avoids this host entirely.
- **Ticker sparklines (`https://data.flowsurface.com`)**: disabled by default; enabled in the app settings. When enabled, Flowsurface fetches 24h price snapshots for the selected exchanges on startup and periodically while the ticker table is open.

Requests to both Flowsurface-hosted endpoints carry only the User-Agent `flowsurface/<version>`. Both hosts are served via Cloudflare, which may log and retain request metadata, including IP addresses, under its own privacy policy; the services themselves serve static files and keep no record of these requests.

Settings, caches, and logs are stored locally and are not encrypted or uploaded. Proxy credentials, data-server tokens, and the optional Anthropic Claude API key are stored in the system keychain. If a proxy is configured, all application traffic uses it.

Flowsurface does not control the privacy practices of data providers, data servers, proxies, Anthropic, Deribit, or Cloudflare.
