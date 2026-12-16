use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use url::Url;

use super::models::{AlbumList, ArtistIndexes, SongList};
use super::{
    Album, AlbumWithSongs, Artist, ArtistWithAlbums, Auth, SearchResults, Song, SubsonicError,
};

const API_VERSION: &str = "1.16.1";
const CLIENT_NAME: &str = "deadwax";
/// Albums requested per `getAlbumList2` page. The API allows at most 500.
pub const ALBUM_PAGE: u32 = 500;

/// Longest wait for a connection to one address, so trying every address
/// after a failure stays quick.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Async Subsonic API client. Cheap to clone. Clones share which address is
/// in use, so a switch made by one request applies to all of them.
#[derive(Clone)]
pub struct SubsonicClient {
    http: reqwest::Client,
    /// Base URLs of the server. The first is the primary, which names the
    /// login, and the rest are alternates tried when it can't be reached.
    bases: Arc<[String]>,
    /// Index into `bases` of the address requests go to.
    active: Arc<AtomicUsize>,
    /// Held while one request tries the other addresses, so failures that
    /// happen together don't each walk the list.
    probe: Arc<tokio::sync::Mutex<()>>,
    username: String,
    auth: Auth,
}

impl SubsonicClient {
    pub fn new(server_url: &str, username: &str, auth: Auth) -> Result<Self, SubsonicError> {
        Self::with_timeout(server_url, username, auth, Duration::from_secs(10))
    }

    pub(crate) fn with_timeout(
        server_url: &str,
        username: &str,
        auth: Auth,
        timeout: Duration,
    ) -> Result<Self, SubsonicError> {
        if !is_http_url(server_url) {
            return Err(SubsonicError::Parse("invalid server URL".into()));
        }
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout.min(CONNECT_TIMEOUT))
            .build()?;
        Ok(Self {
            http,
            bases: Arc::from([server_url.trim_end_matches('/').to_string()]),
            active: Arc::new(AtomicUsize::new(0)),
            probe: Arc::new(tokio::sync::Mutex::new(())),
            username: username.to_string(),
            auth,
        })
    }

    /// Adds other addresses for the same server, tried in order when the
    /// one in use can't be reached. An address that isn't an http(s) URL is
    /// dropped with a warning, and so is one already in the list.
    #[must_use]
    pub fn with_alternates(self, urls: &[String]) -> Self {
        let mut bases = self.bases.to_vec();
        for (i, url) in urls.iter().enumerate() {
            if !is_http_url(url) {
                tracing::warn!(index = i, "ignoring alternate server URL that isn't valid");
                continue;
            }
            let url = url.trim_end_matches('/').to_string();
            if !bases.contains(&url) {
                bases.push(url);
            }
        }
        Self {
            bases: bases.into(),
            active: Arc::new(AtomicUsize::new(0)),
            ..self
        }
    }

    /// The same client with `urls` as its alternates in place of the old
    /// ones, checked the same way as in `with_alternates`. Requests keep
    /// going to the address in use if the new list still has it, and go to
    /// the primary otherwise.
    #[must_use]
    pub fn with_alternate_list(&self, urls: &[String]) -> Self {
        let active = self.active_url();
        let primary = Self {
            bases: Arc::from([self.bases[0].clone()]),
            probe: Arc::new(tokio::sync::Mutex::new(())),
            ..self.clone()
        };
        let client = primary.with_alternates(urls);
        let index = client.bases.iter().position(|b| *b == active).unwrap_or(0);
        client.active.store(index, Ordering::SeqCst);
        client
    }

    /// The alternate addresses, without the primary.
    pub fn alternates(&self) -> &[String] {
        &self.bases[1..]
    }

    /// Whether the server answers a ping at `base`. Doesn't change the
    /// address in use.
    pub async fn reachable(&self, base: &str) -> bool {
        self.http
            .get(format!("{}/rest/ping", base.trim_end_matches('/')))
            .query(&self.query(&[]))
            .send()
            .await
            .is_ok()
    }

    /// The primary address. It names the login, so it stays the same when
    /// requests move to an alternate.
    pub fn server_url(&self) -> &str {
        &self.bases[0]
    }

    #[cfg(test)]
    pub(crate) fn urls(&self) -> &[String] {
        &self.bases
    }

    /// The address requests currently go to.
    pub fn active_url(&self) -> String {
        self.bases[self.active.load(Ordering::SeqCst)].clone()
    }

    /// Checks whether a stream that failed can be retried on another
    /// address. Pings the server, which switches addresses if the active one
    /// can't be reached, and returns `true` when the active address is no
    /// longer the one `failed_url` was built from.
    ///
    /// With a single address, a stream built from that address has nowhere
    /// else to go, so no ping is sent. One built from an address that was
    /// since removed from the list can still retry here.
    pub async fn recover_stream(&self, failed_url: &str) -> bool {
        let stuck = self.bases.len() == 1 && built_from(failed_url, &self.bases[0]);
        if stuck || self.ping().await.is_err() {
            return false;
        }
        !built_from(failed_url, &self.active_url())
    }

    /// Sends a request built for one base URL, moving to another address
    /// when the server can't be reached. Only connection failures and
    /// timeouts move it. Any response, error statuses included, means the
    /// server answered.
    ///
    /// A request that never connected is sent again to the other addresses,
    /// since the server can't have seen it. One that timed out waiting for a
    /// response may already have been applied, and sending a playlist edit
    /// twice would repeat it. So after a timeout only pings go out: the
    /// client switches if the active address no longer answers, and the
    /// request still fails.
    async fn send(
        &self,
        build: impl Fn(&str) -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, SubsonicError> {
        let start = self.active.load(Ordering::SeqCst);
        let first = match build(&self.bases[start]).send().await {
            Err(e) if is_unreachable(&e) && self.bases.len() > 1 => e,
            other => return other.map_err(Into::into),
        };
        let refused = first.is_connect();
        let mut replay = refused;
        let mut error = first;
        let _probe = self.probe.lock().await;
        let now = self.active.load(Ordering::SeqCst);
        let n = self.bases.len();
        // The active address first, since another request may have moved
        // it, then the rest in order. An address that refused the request
        // is not worth sending it to again.
        let candidates = (0..n)
            .map(|k| (now + k) % n)
            .filter(|&i| !(refused && i == start));
        for i in candidates {
            if !replay {
                if self.answers(i).await {
                    self.switch_to(i);
                    break;
                }
                continue;
            }
            match build(&self.bases[i]).send().await {
                Err(e) if e.is_connect() => {}
                Err(e) if e.is_timeout() => {
                    // This address got the request and may have applied it,
                    // so it goes nowhere else. Stay here if it still answers.
                    replay = false;
                    error = e;
                    if self.answers(i).await {
                        self.switch_to(i);
                        break;
                    }
                }
                other => {
                    self.switch_to(i);
                    return other.map_err(Into::into);
                }
            }
        }
        Err(error.into())
    }

    /// Whether the address at `index` gives any response to a ping.
    async fn answers(&self, index: usize) -> bool {
        self.reachable(&self.bases[index]).await
    }

    fn switch_to(&self, index: usize) {
        if self.active.swap(index, Ordering::SeqCst) == index {
            return;
        }
        let host = Url::parse(&self.bases[index])
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_default();
        tracing::info!(%host, "switched server address");
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    fn query(&self, extra: &[(&str, String)]) -> Vec<(String, String)> {
        let (t, s) = self.auth.params();
        let mut q = vec![
            ("u".to_string(), self.username.clone()),
            ("t".to_string(), t),
            ("s".to_string(), s),
            ("v".to_string(), API_VERSION.to_string()),
            ("c".to_string(), CLIENT_NAME.to_string()),
            ("f".to_string(), "json".to_string()),
        ];
        q.extend(extra.iter().map(|(k, v)| (k.to_string(), v.clone())));
        q
    }

    /// Builds a stream URL for a song. It carries auth, so never log or display it.
    pub fn stream_url(&self, song_id: &str) -> String {
        let q = self.query(&[
            ("id", song_id.to_string()),
            ("estimateContentLength", "true".to_string()),
        ]);
        let mut url = Url::parse(&format!("{}/rest/stream", self.active_url()))
            .expect("base URL validated in constructor");
        url.query_pairs_mut().extend_pairs(q);
        url.into()
    }

    pub async fn ping(&self) -> Result<(), SubsonicError> {
        self.call_unit("ping", &[]).await
    }

    async fn envelope(
        &self,
        endpoint: &str,
        params: &[(&str, String)],
    ) -> Result<Value, SubsonicError> {
        let query = self.query(params);
        let resp = self
            .send(|base| {
                self.http
                    .get(format!("{base}/rest/{endpoint}"))
                    .query(&query)
            })
            .await?
            .error_for_status()?;
        let body: Value = resp.json().await?;
        Self::unwrap_envelope(body)
    }

    fn unwrap_envelope(mut body: Value) -> Result<Value, SubsonicError> {
        let mut inner = body
            .get_mut("subsonic-response")
            .map(Value::take)
            .ok_or_else(|| SubsonicError::Parse("missing subsonic-response".into()))?;
        if inner.get("status").and_then(Value::as_str) == Some("failed") {
            let err = inner.get("error");
            return Err(SubsonicError::Api {
                code: err
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_i64)
                    .and_then(|c| i32::try_from(c).ok())
                    .unwrap_or(0),
                message: err
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
                    .to_string(),
            });
        }
        Ok(inner.take())
    }

    /// GET `/rest/<endpoint>` and deserialize the field `key` of the response envelope.
    pub(crate) async fn call<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        params: &[(&str, String)],
        key: &str,
    ) -> Result<T, SubsonicError> {
        let mut inner = self.envelope(endpoint, params).await?;
        let field = inner
            .get_mut(key)
            .map(Value::take)
            .ok_or_else(|| SubsonicError::Parse(format!("missing field {key}")))?;
        serde_json::from_value(field).map_err(|e| SubsonicError::Parse(e.to_string()))
    }

    /// Like `call` for endpoints with no payload.
    pub(crate) async fn call_unit(
        &self,
        endpoint: &str,
        params: &[(&str, String)],
    ) -> Result<(), SubsonicError> {
        self.envelope(endpoint, params).await.map(|_| ())
    }

    pub async fn get_artists(&self) -> Result<Vec<Artist>, SubsonicError> {
        let idx: ArtistIndexes = self.call("getArtists", &[], "artists").await?;
        Ok(idx.index.into_iter().flat_map(|i| i.artist).collect())
    }

    pub async fn get_artist(&self, id: &str) -> Result<ArtistWithAlbums, SubsonicError> {
        self.call("getArtist", &[("id", id.to_string())], "artist")
            .await
    }

    pub async fn get_album(&self, id: &str) -> Result<AlbumWithSongs, SubsonicError> {
        self.call("getAlbum", &[("id", id.to_string())], "album")
            .await
    }

    pub async fn get_random_songs(&self, size: u32) -> Result<Vec<Song>, SubsonicError> {
        let list: SongList = self
            .call(
                "getRandomSongs",
                &[("size", size.to_string())],
                "randomSongs",
            )
            .await?;
        Ok(list.song)
    }

    pub async fn search(&self, query: &str, limit: u32) -> Result<SearchResults, SubsonicError> {
        let n = limit.to_string();
        self.call(
            "search3",
            &[
                ("query", query.to_string()),
                ("artistCount", n.clone()),
                ("albumCount", n.clone()),
                ("songCount", n),
            ],
            "searchResult3",
        )
        .await
    }

    pub async fn get_starred_songs(&self) -> Result<Vec<Song>, SubsonicError> {
        let list: SongList = self.call("getStarred2", &[], "starred2").await?;
        Ok(list.song)
    }

    /// Every album in the library, by name. Pages through `getAlbumList2`
    /// until the server returns a short page, or repeats a page because it
    /// ignores `offset`.
    pub async fn get_all_albums(&self) -> Result<Vec<Album>, SubsonicError> {
        let mut albums = Vec::new();
        let mut offset = 0;
        let mut last_first: Option<String> = None;
        loop {
            let page: AlbumList = self
                .call(
                    "getAlbumList2",
                    &[
                        ("type", "alphabeticalByName".to_string()),
                        ("size", ALBUM_PAGE.to_string()),
                        ("offset", offset.to_string()),
                    ],
                    "albumList2",
                )
                .await?;
            let len = page.album.len();
            let first = page.album.first().map(|a| a.id.clone());
            if first.is_some() && first == last_first {
                return Ok(albums);
            }
            last_first = first;
            albums.extend(page.album);
            if len < ALBUM_PAGE as usize {
                return Ok(albums);
            }
            offset += ALBUM_PAGE;
        }
    }

    pub async fn star(&self, song_id: &str) -> Result<(), SubsonicError> {
        self.call_unit("star", &[("id", song_id.to_string())]).await
    }

    pub async fn unstar(&self, song_id: &str) -> Result<(), SubsonicError> {
        self.call_unit("unstar", &[("id", song_id.to_string())])
            .await
    }

    pub async fn scrobble(
        &self,
        song_id: &str,
        time_ms: i64,
        submission: bool,
    ) -> Result<(), SubsonicError> {
        self.call_unit(
            "scrobble",
            &[
                ("id", song_id.to_string()),
                ("time", time_ms.to_string()),
                ("submission", submission.to_string()),
            ],
        )
        .await
    }

    /// Fetches raw image bytes. A JSON body means the server returned an error envelope.
    pub async fn cover_art(&self, cover_id: &str, size: u32) -> Result<Vec<u8>, SubsonicError> {
        let query = self.query(&[("id", cover_id.to_string()), ("size", size.to_string())]);
        let resp = self
            .send(|base| {
                self.http
                    .get(format!("{base}/rest/getCoverArt"))
                    .query(&query)
            })
            .await?
            .error_for_status()?;
        let is_json = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("json"));
        if is_json {
            let body: Value = resp.json().await?;
            Self::unwrap_envelope(body)?;
            return Err(SubsonicError::Parse("expected image data".into()));
        }
        Ok(resp.bytes().await?.to_vec())
    }
}

/// Whether `url` parses as an http(s) URL with a host.
pub fn is_http_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
}

/// Whether `url` is a request URL built on `base`. The URL went through
/// `Url`, which lowercases the host and drops a default port, so `base` is
/// put through it too before comparing.
fn built_from(url: &str, base: &str) -> bool {
    Url::parse(&format!("{base}/rest/")).is_ok_and(|prefix| url.starts_with(prefix.as_str()))
}

/// Whether a request failed without reaching the server.
fn is_unreachable(e: &reqwest::Error) -> bool {
    e.is_connect() || e.is_timeout()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::json;
    use wiremock::matchers::{path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::super::auth::md5_hex;
    use super::*;

    fn ok() -> ResponseTemplate {
        ResponseTemplate::new(200)
            .set_body_json(json!({"subsonic-response":{"status":"ok","version":"1.16.1"}}))
    }

    #[tokio::test]
    async fn ping_sends_token_auth() {
        let server = MockServer::start().await;
        Mock::given(path("/rest/ping"))
            .and(query_param("u", "alice"))
            .and(query_param("v", "1.16.1"))
            .and(query_param("c", "deadwax"))
            .and(query_param("f", "json"))
            .respond_with(ok())
            .mount(&server)
            .await;
        let c =
            SubsonicClient::new(&server.uri(), "alice", Auth::Password("sesame".into())).unwrap();
        c.ping().await.unwrap();
        let req = &server.received_requests().await.unwrap()[0];
        let q: HashMap<_, _> = req.url.query_pairs().into_owned().collect();
        assert_eq!(q["t"], md5_hex(&format!("sesame{}", q["s"])));
        assert!(!q.contains_key("p"));
    }

    #[tokio::test]
    async fn failed_status_maps_to_api_error() {
        let server = MockServer::start().await;
        Mock::given(path("/rest/ping"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"subsonic-response":{
                "status":"failed","error":{"code":40,"message":"Wrong username or password"}}})),
            )
            .mount(&server)
            .await;
        let c = SubsonicClient::new(&server.uri(), "a", Auth::Password("p".into())).unwrap();
        let err = c.ping().await.unwrap_err();
        assert!(
            matches!(err, SubsonicError::Api { code: 40, .. }),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn token_auth_is_sent_verbatim() {
        let server = MockServer::start().await;
        Mock::given(path("/rest/ping"))
            .and(query_param("t", "abc"))
            .and(query_param("s", "xyz"))
            .respond_with(ok())
            .mount(&server)
            .await;
        let auth = Auth::Token {
            token: "abc".into(),
            salt: "xyz".into(),
        };
        SubsonicClient::new(&server.uri(), "a", auth)
            .unwrap()
            .ping()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn call_deserializes_key_and_keeps_path_prefix() {
        let server = MockServer::start().await;
        Mock::given(path("/music/rest/getThing"))
            .and(query_param("id", "7"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"subsonic-response":{
                "status":"ok","thing":{"n":3}}})),
            )
            .mount(&server)
            .await;
        let url = format!("{}/music/", server.uri());
        let c = SubsonicClient::new(&url, "a", Auth::Password("p".into())).unwrap();
        let v: Value = c
            .call("getThing", &[("id", "7".to_string())], "thing")
            .await
            .unwrap();
        assert_eq!(v["n"], 3);
        assert_eq!(c.server_url(), format!("{}/music", server.uri()));
    }

    #[tokio::test]
    async fn request_timeout_is_reported_and_redacted() {
        let server = MockServer::start().await;
        Mock::given(path("/rest/ping"))
            .respond_with(ok().set_delay(Duration::from_secs(11)))
            .mount(&server)
            .await;
        let c = SubsonicClient::with_timeout(
            &server.uri(),
            "a",
            Auth::Password("p".into()),
            Duration::from_millis(200),
        )
        .unwrap();
        let err = c.ping().await.unwrap_err();
        assert!(matches!(err, SubsonicError::Network(_)), "{err:?}");
        let s = err.to_string();
        assert!(!s.contains("t=") && !s.contains("s=") && !s.contains(&server.uri()));
    }

    #[test]
    fn stream_url_has_id_and_auth() {
        let c =
            SubsonicClient::new("http://h:4533/music", "a", Auth::Password("p".into())).unwrap();
        let u = c.stream_url("so-1");
        for needle in [
            "/music/rest/stream?",
            "id=so-1",
            "t=",
            "s=",
            "estimateContentLength=true",
        ] {
            assert!(u.contains(needle), "{u} missing {needle}");
        }
    }

    const DEAD: &str = "http://127.0.0.1:1";
    const DEAD2: &str = "http://127.0.0.1:2";

    fn with_alts(primary: &str, alts: &[String]) -> SubsonicClient {
        SubsonicClient::new(primary, "alice", Auth::Password("p".into()))
            .unwrap()
            .with_alternates(alts)
    }

    async fn ping_server(times: u64) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(path("/rest/ping"))
            .respond_with(ok())
            .expect(times)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn fails_over_to_reachable_alternate() {
        let alt = ping_server(2).await;
        let c = with_alts(DEAD, &[alt.uri()]);
        c.ping().await.unwrap();
        assert_eq!(c.active_url(), alt.uri());
        assert_eq!(c.server_url(), DEAD);
        let u = c.clone().stream_url("s");
        assert!(u.starts_with(&format!("{}/rest/stream", alt.uri())));
        c.ping().await.unwrap();
    }

    #[tokio::test]
    async fn api_error_does_not_fail_over() {
        let primary = MockServer::start().await;
        Mock::given(path("/rest/ping"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"subsonic-response":{
                "status":"failed","error":{"code":40,"message":"Wrong username or password"}}})),
            )
            .mount(&primary)
            .await;
        let alt = ping_server(0).await;
        let c = with_alts(&primary.uri(), &[alt.uri()]);
        let err = c.ping().await.unwrap_err();
        assert!(
            matches!(err, SubsonicError::Api { code: 40, .. }),
            "{err:?}"
        );
        assert_eq!(c.active_url(), primary.uri());
    }

    #[tokio::test]
    async fn http_error_does_not_fail_over() {
        let primary = MockServer::start().await;
        Mock::given(path("/rest/ping"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&primary)
            .await;
        let alt = ping_server(0).await;
        let c = with_alts(&primary.uri(), &[alt.uri()]);
        let err = c.ping().await.unwrap_err();
        assert!(matches!(err, SubsonicError::Network(_)), "{err:?}");
        assert_eq!(c.active_url(), primary.uri());
    }

    #[tokio::test]
    async fn all_unreachable_returns_error_and_keeps_active() {
        let c = with_alts(DEAD, &[DEAD2.to_string()]);
        let err = c.ping().await.unwrap_err();
        assert!(matches!(err, SubsonicError::Network(_)), "{err:?}");
        assert_eq!(c.active_url(), DEAD);
    }

    #[tokio::test]
    async fn failover_wraps_to_primary() {
        let primary = ping_server(1).await;
        let c = with_alts(&primary.uri(), &[DEAD.to_string()]);
        c.active.store(1, Ordering::SeqCst);
        c.ping().await.unwrap();
        assert_eq!(c.active_url(), primary.uri());
    }

    #[tokio::test]
    async fn concurrent_failure_uses_address_another_task_found() {
        let a = ping_server(0).await;
        let b = ping_server(1).await;
        let c = with_alts(DEAD, &[a.uri(), b.uri()]);
        let guard = c.probe.lock().await;
        let task = tokio::spawn({
            let c = c.clone();
            async move { c.ping().await }
        });
        // Let the request fail on the primary and wait for the probe lock.
        tokio::time::sleep(Duration::from_millis(300)).await;
        c.active.store(2, Ordering::SeqCst);
        drop(guard);
        task.await.unwrap().unwrap();
        assert_eq!(c.active_url(), b.uri());
    }

    #[tokio::test]
    async fn cover_art_fails_over() {
        let alt = MockServer::start().await;
        Mock::given(path("/rest/getCoverArt"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(vec![1u8, 2, 3], "image/png"))
            .mount(&alt)
            .await;
        let c = with_alts(DEAD, &[alt.uri()]);
        assert_eq!(c.cover_art("al-1", 300).await.unwrap(), [1, 2, 3]);
        assert_eq!(c.active_url(), alt.uri());
    }

    #[test]
    fn invalid_alternates_are_dropped() {
        let c = with_alts(
            "https://a.example",
            &[
                "ftp://b".into(),
                "not a url".into(),
                "https://a.example/".into(),
                "https://c.example".into(),
                "https://c.example/".into(),
            ],
        );
        assert_eq!(&*c.bases, ["https://a.example", "https://c.example"]);
    }

    fn slow_client(primary: &str, alt: &str) -> SubsonicClient {
        SubsonicClient::with_timeout(
            primary,
            "alice",
            Auth::Password("p".into()),
            Duration::from_millis(300),
        )
        .unwrap()
        .with_alternates(&[alt.to_string()])
    }

    #[tokio::test]
    async fn response_timeout_does_not_replay_request() {
        let primary = MockServer::start().await;
        Mock::given(path("/rest/updatePlaylist"))
            .respond_with(ok().set_delay(Duration::from_secs(2)))
            .mount(&primary)
            .await;
        Mock::given(path("/rest/ping"))
            .respond_with(ok())
            .mount(&primary)
            .await;
        let alt = MockServer::start().await;
        Mock::given(path("/rest/updatePlaylist"))
            .respond_with(ok())
            .expect(0)
            .mount(&alt)
            .await;
        let c = slow_client(&primary.uri(), &alt.uri());
        let err = c.call_unit("updatePlaylist", &[]).await.unwrap_err();
        assert!(matches!(err, SubsonicError::Network(_)), "{err:?}");
        assert_eq!(c.active_url(), primary.uri());
    }

    #[tokio::test]
    async fn response_timeout_switches_when_active_stops_answering() {
        let primary = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ok().set_delay(Duration::from_secs(2)))
            .mount(&primary)
            .await;
        let alt = MockServer::start().await;
        Mock::given(path("/rest/ping"))
            .respond_with(ok())
            .mount(&alt)
            .await;
        Mock::given(path("/rest/updatePlaylist"))
            .respond_with(ok())
            .expect(0)
            .mount(&alt)
            .await;
        let c = slow_client(&primary.uri(), &alt.uri());
        c.call_unit("updatePlaylist", &[]).await.unwrap_err();
        assert_eq!(c.active_url(), alt.uri());
    }

    #[tokio::test]
    async fn timeout_on_replay_stops_replaying() {
        let slow = MockServer::start().await;
        Mock::given(path("/rest/updatePlaylist"))
            .respond_with(ok().set_delay(Duration::from_secs(2)))
            .expect(1)
            .mount(&slow)
            .await;
        Mock::given(path("/rest/ping"))
            .respond_with(ok())
            .mount(&slow)
            .await;
        let last = MockServer::start().await;
        Mock::given(path("/rest/updatePlaylist"))
            .respond_with(ok())
            .expect(0)
            .mount(&last)
            .await;
        let c = SubsonicClient::with_timeout(
            DEAD,
            "alice",
            Auth::Password("p".into()),
            Duration::from_millis(300),
        )
        .unwrap()
        .with_alternates(&[slow.uri(), last.uri()]);
        let err = c.call_unit("updatePlaylist", &[]).await.unwrap_err();
        assert!(matches!(err, SubsonicError::Network(_)), "{err:?}");
        assert_eq!(c.active_url(), slow.uri());
    }

    #[tokio::test]
    async fn recover_stream_without_alternates_does_not_ping() {
        let server = ping_server(0).await;
        let c = client_for(&server);
        assert!(!c.recover_stream(&c.stream_url("s")).await);
    }

    #[tokio::test]
    async fn recover_stream_after_removing_the_alternate_retries_on_primary() {
        let primary = ping_server(1).await;
        let alt = MockServer::start().await;
        let on_alt = with_alts(&primary.uri(), &[alt.uri()]);
        on_alt.switch_to(1);
        let failed = on_alt.stream_url("s");
        let c = client_for(&primary);
        assert!(c.recover_stream(&failed).await);
    }

    #[test]
    fn built_from_compares_canonical_forms() {
        let c = SubsonicClient::new(
            "https://Music.example:443/sub",
            "a",
            Auth::Password("p".into()),
        )
        .unwrap();
        let url = c.stream_url("s");
        assert!(built_from(&url, "https://Music.example:443/sub"));
        assert!(built_from(&url, "https://music.example/sub"));
        assert!(!built_from(&url, "https://music.example"));
        assert!(!built_from(&url, "https://other.example/sub"));
    }

    #[tokio::test]
    async fn recover_stream_reports_switch_once() {
        let alt = ping_server(2).await;
        let c = with_alts(DEAD, &[alt.uri()]);
        let old = c.stream_url("s");
        assert!(c.recover_stream(&old).await);
        let new = c.stream_url("s");
        assert!(!c.recover_stream(&new).await);
    }

    fn fixture(body: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_raw(body.to_string(), "application/json")
    }

    fn client_for(server: &MockServer) -> SubsonicClient {
        SubsonicClient::new(&server.uri(), "alice", Auth::Password("p".into())).unwrap()
    }

    #[tokio::test]
    async fn get_artists_flattens_indexes() {
        let server = MockServer::start().await;
        Mock::given(path("/rest/getArtists"))
            .respond_with(fixture(include_str!(
                "../../tests/fixtures/get_artists.json"
            )))
            .mount(&server)
            .await;
        let artists = client_for(&server).get_artists().await.unwrap();
        let names: Vec<_> = artists.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["Aimer", "Ado", "YOASOBI"]);
        assert_eq!(artists[0].album_count, 4);
        assert_eq!(artists[1].cover_art, None);
    }

    #[tokio::test]
    async fn get_artist_parses_albums() {
        let server = MockServer::start().await;
        Mock::given(path("/rest/getArtist"))
            .and(query_param("id", "ar-1"))
            .respond_with(fixture(include_str!(
                "../../tests/fixtures/get_artist.json"
            )))
            .mount(&server)
            .await;
        let a = client_for(&server).get_artist("ar-1").await.unwrap();
        assert_eq!(a.artist.name, "Aimer");
        assert_eq!(a.albums.len(), 2);
        assert_eq!(a.albums[1].year, Some(2020));
    }

    #[tokio::test]
    async fn get_album_parses_songs_and_starred() {
        let server = MockServer::start().await;
        Mock::given(path("/rest/getAlbum"))
            .and(query_param("id", "al-1"))
            .respond_with(fixture(include_str!("../../tests/fixtures/get_album.json")))
            .mount(&server)
            .await;
        let a = client_for(&server).get_album("al-1").await.unwrap();
        assert_eq!(a.songs.len(), 2);
        assert!(!a.songs[0].starred);
        assert!(a.songs[1].starred);
        assert_eq!(a.songs[0].bit_rate, Some(900));
        assert_eq!(a.songs[0].suffix.as_deref(), Some("flac"));
        let s = &a.songs[0];
        assert_eq!(s.disc_number, Some(1));
        assert_eq!(s.genre.as_deref(), Some("J-Pop"));
        assert_eq!(s.play_count, Some(12));
        assert_eq!(s.size, Some(31_457_280));
        assert_eq!(s.sampling_rate, Some(96_000));
        assert_eq!(s.bit_depth, Some(24));
        assert_eq!(a.songs[1].sampling_rate, None);
        assert_eq!(a.album.genre.as_deref(), Some("J-Pop"));
        assert_eq!(a.album.play_count, Some(7));
        assert_eq!(
            a.album.music_brainz_id.as_deref(),
            Some("1b2c3d4e-0000-4000-8000-123456789abc")
        );
    }

    #[tokio::test]
    async fn album_with_missing_fields_parses() {
        let server = MockServer::start().await;
        Mock::given(path("/rest/getAlbum"))
            .respond_with(fixture(include_str!(
                "../../tests/fixtures/get_album_sparse.json"
            )))
            .mount(&server)
            .await;
        let a = client_for(&server).get_album("al-9").await.unwrap();
        let s = &a.songs[0];
        assert_eq!(s.title, "旋律");
        assert_eq!(s.duration, 0);
        assert_eq!(s.cover_art, None);
        assert_eq!(s.year, None);
        assert_eq!(s.album, "");
        assert!(!s.starred);
        assert_eq!(a.album.artist, "");
    }

    #[tokio::test]
    async fn random_songs_sends_size() {
        let server = MockServer::start().await;
        Mock::given(path("/rest/getRandomSongs"))
            .and(query_param("size", "200"))
            .respond_with(fixture(include_str!(
                "../../tests/fixtures/get_random_songs.json"
            )))
            .mount(&server)
            .await;
        let songs = client_for(&server).get_random_songs(200).await.unwrap();
        assert_eq!(songs.len(), 2);
    }

    #[tokio::test]
    async fn search_returns_grouped_results() {
        let server = MockServer::start().await;
        Mock::given(path("/rest/search3"))
            .and(query_param("query", "aimer"))
            .and(query_param("artistCount", "20"))
            .and(query_param("albumCount", "20"))
            .and(query_param("songCount", "20"))
            .respond_with(fixture(include_str!("../../tests/fixtures/search3.json")))
            .mount(&server)
            .await;
        let r = client_for(&server).search("aimer", 20).await.unwrap();
        assert_eq!((r.artists.len(), r.albums.len(), r.songs.len()), (1, 2, 3));
    }

    /// A `getAlbumList2` body holding `ids` as albums.
    fn album_page(ids: impl IntoIterator<Item = String>) -> ResponseTemplate {
        let album: Vec<_> = ids
            .into_iter()
            .map(|id| json!({"id": id, "name": format!("Album {id}")}))
            .collect();
        ResponseTemplate::new(200).set_body_json(json!({"subsonic-response":{
            "status":"ok","version":"1.16.1","albumList2":{"album":album}
        }}))
    }

    async fn mount_album_page(server: &MockServer, offset: u32, page: ResponseTemplate) {
        Mock::given(path("/rest/getAlbumList2"))
            .and(query_param("type", "alphabeticalByName"))
            .and(query_param("size", "500"))
            .and(query_param("offset", offset.to_string()))
            .respond_with(page)
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn get_all_albums_pages_until_short_page() {
        let server = MockServer::start().await;
        let full = (0..ALBUM_PAGE).map(|i| format!("al-{i}"));
        mount_album_page(&server, 0, album_page(full)).await;
        mount_album_page(&server, 500, album_page(["last".to_string()])).await;
        let albums = client_for(&server).get_all_albums().await.unwrap();
        assert_eq!(albums.len(), 501);
        assert_eq!(albums[500].id, "last");
    }

    #[tokio::test]
    async fn get_all_albums_stops_when_offset_is_ignored() {
        let server = MockServer::start().await;
        let full = (0..ALBUM_PAGE).map(|i| format!("al-{i}"));
        Mock::given(path("/rest/getAlbumList2"))
            .respond_with(album_page(full))
            .expect(2)
            .mount(&server)
            .await;
        let albums = client_for(&server).get_all_albums().await.unwrap();
        assert_eq!(albums.len(), 500);
    }

    #[tokio::test]
    async fn get_all_albums_stops_on_empty_page() {
        let server = MockServer::start().await;
        let full = (0..ALBUM_PAGE).map(|i| format!("al-{i}"));
        mount_album_page(&server, 0, album_page(full)).await;
        let empty = ResponseTemplate::new(200).set_body_json(json!({"subsonic-response":{
            "status":"ok","version":"1.16.1","albumList2":{}
        }}));
        mount_album_page(&server, 500, empty).await;
        let albums = client_for(&server).get_all_albums().await.unwrap();
        assert_eq!(albums.len(), 500);
    }

    #[tokio::test]
    async fn starred_songs_come_from_getstarred2() {
        let server = MockServer::start().await;
        Mock::given(path("/rest/getStarred2"))
            .respond_with(fixture(include_str!(
                "../../tests/fixtures/get_starred2.json"
            )))
            .mount(&server)
            .await;
        let songs = client_for(&server).get_starred_songs().await.unwrap();
        assert_eq!(songs.len(), 2);
        assert!(songs.iter().all(|s| s.starred));
    }

    #[tokio::test]
    async fn star_and_unstar_send_id() {
        let server = MockServer::start().await;
        for ep in ["star", "unstar"] {
            Mock::given(path(format!("/rest/{ep}")))
                .and(query_param("id", "so-1"))
                .respond_with(ok())
                .expect(1)
                .mount(&server)
                .await;
        }
        let c = client_for(&server);
        c.star("so-1").await.unwrap();
        c.unstar("so-1").await.unwrap();
    }

    #[tokio::test]
    async fn scrobble_sends_submission_and_time() {
        let server = MockServer::start().await;
        Mock::given(path("/rest/scrobble"))
            .and(query_param("id", "so-1"))
            .and(query_param("submission", "true"))
            .and(query_param("time", "1700000000000"))
            .respond_with(ok())
            .expect(1)
            .mount(&server)
            .await;
        client_for(&server)
            .scrobble("so-1", 1_700_000_000_000, true)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn cover_art_returns_bytes() {
        let server = MockServer::start().await;
        let bytes: Vec<u8> = vec![0xff, 0xd8, 0xff, 0xe0, 0, 1, 2, 3];
        Mock::given(path("/rest/getCoverArt"))
            .and(query_param("id", "al-1"))
            .and(query_param("size", "300"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(bytes.clone(), "image/jpeg"))
            .mount(&server)
            .await;
        let got = client_for(&server).cover_art("al-1", 300).await.unwrap();
        assert_eq!(got, bytes);
    }

    #[tokio::test]
    async fn cover_art_json_body_is_api_error() {
        let server = MockServer::start().await;
        Mock::given(path("/rest/getCoverArt"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"subsonic-response":{"status":"failed","error":{"code":70,"message":"not found"}}}"#,
                "application/json",
            ))
            .mount(&server)
            .await;
        let err = client_for(&server).cover_art("x", 300).await.unwrap_err();
        assert!(
            matches!(err, SubsonicError::Api { code: 70, .. }),
            "{err:?}"
        );
    }

    #[test]
    fn alternate_list_replaces_alternates() {
        let c = with_alts("http://a", &["http://b".into(), "http://c".into()]);
        let c = c.with_alternate_list(&["http://d".into()]);
        assert_eq!(c.alternates(), ["http://d".to_string()]);
        assert_eq!(c.server_url(), "http://a");
    }

    #[test]
    fn alternate_list_keeps_active_address() {
        let c = with_alts("http://a", &["http://b".into(), "http://c".into()]);
        c.switch_to(2);
        let c = c.with_alternate_list(&["http://c".into(), "http://d".into()]);
        assert_eq!(c.active_url(), "http://c");
    }

    #[test]
    fn removing_active_alternate_falls_back_to_primary() {
        let c = with_alts("http://a", &["http://b".into()]);
        c.switch_to(1);
        let c = c.with_alternate_list(&[]);
        assert_eq!(c.active_url(), "http://a");
    }

    #[tokio::test]
    async fn reachable_reports_answer_without_switching() {
        let alt = ping_server(1).await;
        let c = with_alts(DEAD2, &[alt.uri()]);
        assert!(c.reachable(&alt.uri()).await);
        assert!(!c.reachable(DEAD).await);
        assert_eq!(c.active_url(), DEAD2);
    }
}
