use std::collections::HashMap;
use std::time::Duration;

use informed_pit::db;
use informed_pit::eventlog::EventLog;
use informed_pit::http::{Http, Service};
use informed_pit::news::{bing_publisher_url, canonical_link, rss, search_title, NewsEndpoints};
use rusqlite::Connection;
use tempfile::TempDir;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const RSS_OK: &str = include_str!("fixtures/news/rss_ok.xml");
const RSS_EMPTY: &str = include_str!("fixtures/news/rss_empty.xml");
const RSS_CONSENT: &str = include_str!("fixtures/news/rss_consent.html");

struct Fx {
    _dir: TempDir,
    conn: Connection,
    log: EventLog,
    http: Http,
    server: MockServer,
    ep: NewsEndpoints,
}

async fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("pit.db")).unwrap();
    let mut spacing = HashMap::new();
    spacing.insert(Service::Rss, Duration::from_millis(1));
    let http = Http::with_spacing(EventLog::new(dir.path()), spacing)
        .with_backoff_base(Duration::from_millis(1));
    let server = MockServer::start().await;
    let ep = NewsEndpoints {
        rss_base: server.uri(),
    };
    Fx {
        log: EventLog::new(dir.path()),
        _dir: dir,
        conn,
        http,
        server,
        ep,
    }
}

fn xml(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.to_string(), "application/rss+xml; charset=utf-8")
}

// ---- rss ----

#[tokio::test]
async fn rss_parses_items_and_pubdate() {
    let fx = fx().await;
    Mock::given(method("GET"))
        .and(path("/news/search"))
        .and(query_param("q", "\"federal reserve\""))
        .and(query_param("format", "rss"))
        .and(query_param("qft", "interval=\"7\""))
        .respond_with(xml(RSS_OK))
        .expect(1)
        .mount(&fx.server)
        .await;

    let hits = rss::search(&fx.http, &fx.ep, "\"federal reserve\"", 7)
        .await
        .unwrap();
    assert_eq!(hits.len(), 3);

    let h = &hits[0];
    assert_eq!(h.title, "Fed holds rates steady, signals caution");
    assert!(h
        .link
        .starts_with("http://www.bing.com/news/apiclick.aspx?"));
    assert_eq!(h.source, "Reuters");
    // Bing says "14:30:00 GMT" but means Pacific wall time: 2026-11-18 22:30:00 UTC.
    assert_eq!(h.rss_pub_ts, Some(1_795_041_000));
    assert_eq!(
        h.snippet,
        "The Federal Reserve left rates unchanged on Wednesday and signalled caution about cuts."
    );

    // XML entities are decoded in titles; the double-escaped snippet loses its markup.
    assert_eq!(hits[1].title, "Markets react to Powell & the rate decision");
    assert_eq!(
        hits[1].snippet,
        "Stocks & bonds moved after Powell's remarks."
    );
    // No pubDate and no <source>: kept, with None / empty; a CDATA description is read.
    assert_eq!(hits[2].rss_pub_ts, None);
    assert_eq!(hits[2].source, "");
    assert_eq!(hits[2].snippet, "What the minutes say about the next move.");
}

#[tokio::test]
async fn rss_empty_channel_is_ok_empty() {
    let fx = fx().await;
    Mock::given(method("GET"))
        .and(path("/news/search"))
        .respond_with(xml(RSS_EMPTY))
        .mount(&fx.server)
        .await;
    let hits = rss::search(&fx.http, &fx.ep, "\"nothing here\"", 7)
        .await
        .unwrap();
    assert!(hits.is_empty());
}

#[tokio::test]
async fn rss_html_consent_page_is_error() {
    let fx = fx().await;
    // 200 with an HTML content type.
    Mock::given(method("GET"))
        .and(path("/news/search"))
        .and(query_param("q", "\"consent\""))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(RSS_CONSENT, "text/html; charset=utf-8"),
        )
        .mount(&fx.server)
        .await;
    let err = rss::search(&fx.http, &fx.ep, "\"consent\"", 7)
        .await
        .unwrap_err();
    assert!(matches!(err.kind, rss::RssErrorKind::Html), "{err}");
    assert_eq!(err.http_status, Some(200));
    assert!(err.raw_path.is_some(), "the offending body is kept");

    // HTML served with an XML content type: no <channel>, so still an error.
    Mock::given(method("GET"))
        .and(path("/news/search"))
        .and(query_param("q", "\"disguised\""))
        .respond_with(xml(RSS_CONSENT))
        .mount(&fx.server)
        .await;
    assert!(rss::search(&fx.http, &fx.ep, "\"disguised\"", 7)
        .await
        .is_err());

    // Truncated XML and a 404 are errors too.
    Mock::given(method("GET"))
        .and(path("/news/search"))
        .and(query_param("q", "\"cut\""))
        .respond_with(xml(&RSS_OK[..RSS_OK.len() / 2]))
        .mount(&fx.server)
        .await;
    assert!(rss::search(&fx.http, &fx.ep, "\"cut\"", 7).await.is_err());
    Mock::given(method("GET"))
        .and(path("/news/search"))
        .and(query_param("q", "\"gone\""))
        .respond_with(ResponseTemplate::new(404))
        .mount(&fx.server)
        .await;
    let err = rss::search(&fx.http, &fx.ep, "\"gone\"", 7)
        .await
        .unwrap_err();
    assert_eq!(err.http_status, Some(404));
}

// ---- the one search per candidate ----

/// `(candidate_id, query, ok, n_results, http_status)` of a `searches` row.
type SearchRow = (i64, String, bool, Option<i64>, Option<i64>);

#[tokio::test]
async fn search_title_records_one_row_and_never_fails() {
    let fx = fx().await;
    Mock::given(method("GET"))
        .and(path("/news/search"))
        .and(query_param("q", "Will the Fed cut rates?"))
        .respond_with(xml(RSS_OK))
        .expect(1)
        .mount(&fx.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/news/search"))
        .and(query_param("q", "Gone"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&fx.server)
        .await;
    assert!(
        search_title(
            &fx.http,
            &fx.conn,
            &fx.log,
            &fx.ep,
            "Will the Fed cut rates?",
            7
        )
        .await
    );
    assert!(!search_title(&fx.http, &fx.conn, &fx.log, &fx.ep, "Gone", 8).await);
    let rows: Vec<SearchRow> = fx
        .conn
        .prepare("SELECT candidate_id, query, ok, n_results, http_status FROM searches WHERE source = 'rss' ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        vec![
            (
                7,
                "Will the Fed cut rates?".into(),
                true,
                Some(3),
                Some(200)
            ),
            (8, "Gone".into(), false, None, Some(404)),
        ]
    );
}

// ---- canonical links ----

#[test]
fn canonical_link_lowercases_host_drops_fragment_and_utm() {
    assert_eq!(
        canonical_link("HTTPS://WWW.Example.COM/Path?id=5&utm_source=x&UTM_Medium=y&b=2#frag"),
        "https://www.example.com/Path?id=5&b=2"
    );
    assert_eq!(
        canonical_link("https://example.com/a?utm_campaign=z"),
        "https://example.com/a"
    );
    // A Bing click link stands for its publisher URL; the click link's own parameters do not matter.
    assert_eq!(
        canonical_link(
            "http://WWW.bing.com/news/apiclick.aspx?ref=FexRss&tid=1&url=https%3a%2f%2fExample.com%2fa%3futm_source%3dz%26id%3d5&c=9"
        ),
        "https://example.com/a?id=5"
    );
    // Other Bing and Google URLs are left as they are.
    assert_eq!(
        canonical_link("https://news.google.com/rss/articles/CBMi?oc=5"),
        "https://news.google.com/rss/articles/CBMi?oc=5"
    );
    assert_eq!(canonical_link("not a url"), "not a url");
}

// ---- Bing click links ----

#[test]
fn bing_publisher_url_is_the_plain_url_parameter() {
    let u = |s: &str| reqwest::Url::parse(s).unwrap();
    let click = |target: &str| {
        format!("http://www.bing.com/news/apiclick.aspx?ref=FexRss&aid=&tid=t&url={target}&c=1&mkt=en-us")
    };
    assert_eq!(
        bing_publisher_url(&u(&click(
            "https%3a%2f%2fapnews.com%2farticle%2fabc%3fx%3d1"
        ))),
        Some("https://apnews.com/article/abc?x=1".to_string())
    );
    assert_eq!(
        bing_publisher_url(&u(&click("http%3a%2f%2fexample.com%2fa"))),
        Some("http://example.com/a".to_string())
    );
    // Refused: not http(s), a Bing target, a target that is not a URL, no url parameter, another path or host.
    for bad in [
        "ftp%3a%2f%2fexample.com%2fa",
        "javascript%3aalert(1)",
        "https%3a%2f%2fwww.bing.com%2fnews%2fx",
        "not+a+url",
    ] {
        assert_eq!(bing_publisher_url(&u(&click(bad))), None, "{bad}");
    }
    assert_eq!(
        bing_publisher_url(&u("http://www.bing.com/news/apiclick.aspx?ref=FexRss")),
        None
    );
    assert_eq!(
        bing_publisher_url(&u(
            "http://www.bing.com/search?url=https%3a%2f%2fexample.com"
        )),
        None
    );
    assert_eq!(
        bing_publisher_url(&u(
            "http://example.com/news/apiclick.aspx?url=https%3a%2f%2fexample.com"
        )),
        None
    );
}

#[test]
fn bing_format_sample_parses_and_every_link_resolves() {
    // Synthetic sample (fake titles and URLs) in the structure of a live Bing response, checked 2026-11-19.
    let real = include_str!("fixtures/news/bing_sample.xml");
    let hits = rss::parse_feed(real).unwrap();
    assert_eq!(
        hits.len(),
        4,
        "the channel's own <link> and <image> are not items"
    );
    for h in &hits {
        assert!(
            h.link
                .starts_with("http://www.bing.com/news/apiclick.aspx?"),
            "{}",
            h.link
        );
        assert!(h.rss_pub_ts.is_some(), "{}", h.title);
        assert!(!h.source.is_empty() && !h.snippet.is_empty() && !h.title.is_empty());
        let url = reqwest::Url::parse(&h.link).unwrap();
        let publisher = bing_publisher_url(&url).expect("publisher url");
        assert!(publisher.starts_with("https://"), "{publisher}");
        assert!(!publisher.contains("bing.com"));
    }
    // "Thu, 19 Nov 2026 09:00:00 GMT" is 09:00 Pacific = 17:00 UTC.
    assert_eq!(hits[0].rss_pub_ts, Some(1_795_107_600));
    assert_eq!(hits[0].source, "Sample Wire");
}

#[test]
fn bing_pub_date_is_pacific_wall_time_labelled_gmt() {
    let ts = rss::parse_pub_date;
    // Standard time (+8): the live-checked case.
    assert_eq!(ts("Thu, 19 Nov 2026 09:00:00 GMT"), Some(1_795_107_600));
    // Daylight time (+7) in summer: 12:00 Pacific is 19:00 UTC.
    assert_eq!(ts("Mon, 15 Jun 2026 12:00:00 GMT"), Some(1_781_550_000));
    // 2027: daylight time starts Sunday 14 March at 02:00 and ends Sunday 7 November at 02:00 (Pacific).
    assert_eq!(ts("Sun, 14 Mar 2027 01:59:00 GMT"), Some(1_805_018_340)); // 09:59 UTC (+8)
    assert_eq!(ts("Sun, 14 Mar 2027 03:00:00 GMT"), Some(1_805_018_400)); // 10:00 UTC (+7)
    assert_eq!(ts("Sun, 07 Nov 2027 01:59:00 GMT"), Some(1_825_577_940)); // 08:59 UTC (+7)
    assert_eq!(ts("Sun, 07 Nov 2027 02:00:00 GMT"), Some(1_825_581_600)); // 10:00 UTC (+8)
    assert_eq!(ts("not a date"), None);
    // A zero offset in any spelling gets the Pacific reading; another stated offset is trusted as written.
    assert_eq!(ts("Thu, 19 Nov 2026 09:00:00 +0000"), Some(1_795_107_600));
    assert_eq!(ts("Thu, 19 Nov 2026 09:00:00 UT"), Some(1_795_107_600));
    assert_eq!(ts("Thu, 19 Nov 2026 09:00:00 -0500"), Some(1_795_096_800)); // 14:00 UTC
    assert_eq!(ts("Thu, 19 Nov 2026 09:00:00 +0100"), Some(1_795_075_200)); // 08:00 UTC
}
