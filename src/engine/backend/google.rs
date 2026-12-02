//! Google Sheets API v4 over HTTPS. The wire types are private to this file: domain types go
//! in, and `Meta`, `Values`, and counts come out. Every request carries a bearer token no wider
//! than the operation needs. 5xx answers are retried with jittered backoff, and a refused read
//! waits for the quota's minute to reopen.

use super::{Meta, Render, TabMeta, Values};
use crate::auth::{Scope, ServiceAccountEmail, TokenSource};
use crate::engine::error::Error;
use crate::engine::model::{
    Block, Cell, Col, GridSize, Range, SpreadsheetId, TabId, TabTitle, WriteMode,
};
use crate::net::{self, NetError};
use reqwest::{Method, RequestBuilder, StatusCode, Url};
use secrecy::ExposeSecret;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::time::Duration;
use tokio::time::Instant;

const API: &str = "https://sheets.googleapis.com/v4/spreadsheets";
const HOST: &str = "sheets.googleapis.com";
const META_FIELDS: &str = "properties.title,sheets.properties(sheetId,title,index,sheetType,gridProperties(rowCount,columnCount))";
const FORMAT_FIELDS: &str =
    "sheets(properties.title,data(startColumn,rowData.values.effectiveFormat.numberFormat.type))";
const DATE_FORMATS: [&str; 3] = ["DATE", "TIME", "DATE_TIME"];
/// Retries of a 5xx or a failed connection after the first attempt, so at most five requests
/// and about 15 seconds of waiting.
const RETRIES: u32 = 4;
/// Google counts read requests, and separately write requests, per user per minute (60 each
/// by default), and once it refuses, the refusals end within the minute. A refused request is
/// not counted, so asking again while refused costs no quota.
const QUOTA_WINDOW: Duration = Duration::from_secs(60);

pub struct Google {
    http: reqwest::Client,
    tokens: TokenSource,
    base: Url,
    backoff: Duration,
    /// How often a refused request asks again.
    quota_poll: Duration,
    /// How long after the first refusal reads keep asking before they fail with when to
    /// retry. Live, Google admitted again 11 to 40 seconds after its first refusal, and this
    /// still ends inside the 60 seconds many MCP clients allow a tool call.
    quota_wait: Duration,
    /// When the read quota's current run of refusals began. Every request measures its wait
    /// from here, so the several requests of one tool call wait `quota_wait` in all, not each.
    reads_refused: std::sync::Mutex<Option<Instant>>,
    #[cfg(test)]
    sent: std::sync::Mutex<Vec<Sent>>,
}

/// What one attempt leaves to do.
enum Next {
    Done(Result<Vec<u8>, Error>),
    /// Retry after the next jittered backoff step.
    Backoff,
    /// Retry after this long.
    Wait(Duration),
}

/// Google's `Retry-After` in seconds, when it sends one.
fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    let value = response.headers().get(reqwest::header::RETRY_AFTER)?;
    let seconds = value.to_str().ok()?.trim().parse().ok()?;
    Some(Duration::from_secs(seconds))
}

/// One HTTP attempt: the operation, when it started, Google's status (none when the
/// transport failed), the backoff slept before it, how long it took, and the bytes of a
/// successful body.
#[cfg(test)]
#[derive(Clone, Debug)]
pub struct Sent {
    pub op: &'static str,
    pub at: Instant,
    pub status: Option<u16>,
    pub waited: Duration,
    pub took: Duration,
    pub bytes: usize,
}

impl Google {
    pub fn new(tokens: TokenSource) -> Result<Self, NetError> {
        Ok(Google {
            http: net::client()?,
            tokens,
            base: Url::parse(API).expect("the API base is a valid URL"),
            backoff: Duration::from_secs(1),
            quota_poll: Duration::from_secs(5),
            quota_wait: Duration::from_secs(45),
            reads_refused: std::sync::Mutex::default(),
            #[cfg(test)]
            sent: std::sync::Mutex::default(),
        })
    }

    /// Against a local mock server, with millisecond waits.
    #[cfg(test)]
    pub fn at(base: &str, tokens: TokenSource) -> Self {
        Google {
            http: net::plain_http_client(),
            tokens,
            base: Url::parse(base).unwrap(),
            backoff: Duration::from_millis(1),
            quota_poll: Duration::from_millis(5),
            quota_wait: Duration::from_millis(45),
            reads_refused: std::sync::Mutex::default(),
            sent: std::sync::Mutex::default(),
        }
    }

    /// Every attempt so far, retries included, in the order they finished.
    #[cfg(test)]
    pub fn sent(&self) -> Vec<Sent> {
        self.sent.lock().expect("sent lock").clone()
    }

    pub fn email(&self) -> &ServiceAccountEmail {
        self.tokens.email()
    }

    pub async fn meta(&self, id: &SpreadsheetId) -> Result<Meta, Error> {
        let url = self.url(id, &[]);
        let body = self
            .send("meta", Scope::ReadOnly, |http| {
                http.get(url.clone()).query(&[("fields", META_FIELDS)])
            })
            .await?;
        let wire: SpreadsheetWire = decode(&body)?;
        let tabs = wire
            .sheets
            .into_iter()
            .map(|s| s.properties)
            .filter(|p| p.sheet_type.as_deref().is_none_or(|t| t == "GRID"))
            .map(|p| {
                let grid = p.grid_properties.unwrap_or_default();
                TabMeta {
                    id: TabId(p.sheet_id),
                    title: TabTitle::new(p.title),
                    index: p.index,
                    grid: GridSize {
                        rows: grid.row_count,
                        cols: grid.column_count,
                    },
                }
            })
            .collect();
        Ok(Meta {
            title: wire.properties.title,
            tabs,
        })
    }

    pub async fn get(
        &self,
        id: &SpreadsheetId,
        ranges: &[Range],
        render: Render,
    ) -> Result<Vec<Values>, Error> {
        let url = self.url(id, &["values:batchGet"]);
        let mut query: Vec<(&str, String)> = vec![
            ("majorDimension", "ROWS".to_owned()),
            ("valueRenderOption", render_option(render).to_owned()),
            ("dateTimeRenderOption", "SERIAL_NUMBER".to_owned()),
            ("fields", "valueRanges(range,values)".to_owned()),
        ];
        query.extend(ranges.iter().map(|r| ("ranges", r.to_string())));
        let body = self
            .send("get", Scope::ReadOnly, |http| {
                http.get(url.clone()).query(&query)
            })
            .await?;
        let wire: BatchWire = decode(&body)?;
        if wire.value_ranges.len() != ranges.len() {
            return Err(Error::BadResponse);
        }
        Ok(wire
            .value_ranges
            .into_iter()
            .map(|r| r.values.into_iter().map(cells).collect())
            .collect())
    }

    /// One `spreadsheets.get` whose field mask admits only each cell's number-format type.
    pub async fn date_columns(
        &self,
        id: &SpreadsheetId,
        ranges: &[Range],
    ) -> Result<Vec<Vec<Col>>, Error> {
        let url = self.url(id, &[]);
        let mut query = vec![("fields", FORMAT_FIELDS.to_owned())];
        query.extend(ranges.iter().map(|r| ("ranges", r.to_string())));
        let body = self
            .send("formats", Scope::ReadOnly, |http| {
                http.get(url.clone()).query(&query)
            })
            .await?;
        let wire: FormatsWire = decode(&body)?;
        let mut by_tab: HashMap<String, BTreeSet<u32>> = HashMap::new();
        for sheet in wire.sheets {
            let cols = by_tab.entry(sheet.properties.title).or_default();
            for grid in sheet.data {
                for row in grid.row_data {
                    for (cell, c) in row.values.into_iter().zip(grid.start_column..) {
                        let kind = cell
                            .effective_format
                            .and_then(|f| f.number_format)
                            .and_then(|n| n.kind);
                        if kind.is_some_and(|k| DATE_FORMATS.contains(&k.as_str())) {
                            cols.insert(c);
                        }
                    }
                }
            }
        }
        Ok(ranges
            .iter()
            .map(|r| {
                by_tab
                    .get(r.tab.as_str())
                    .map(|cols| cols.iter().map(|&c| Col(c)).collect())
                    .unwrap_or_default()
            })
            .collect())
    }

    /// Google leaves trailing empty rows out of a read, so the longest range's row count is
    /// the extent. The response's `range` cannot stand in: it echoes the range requested, not
    /// the filled part. Cells deserialize into `IgnoredAny`, so no value is ever decoded.
    pub async fn extent(&self, id: &SpreadsheetId, ranges: &[Range]) -> Result<u32, Error> {
        let url = self.url(id, &["values:batchGet"]);
        let mut query: Vec<(&str, String)> = vec![
            ("majorDimension", "ROWS".to_owned()),
            ("valueRenderOption", "UNFORMATTED_VALUE".to_owned()),
            ("fields", "valueRanges.values".to_owned()),
        ];
        query.extend(ranges.iter().map(|r| ("ranges", r.to_string())));
        let body = self
            .send("extent", Scope::ReadOnly, |http| {
                http.get(url.clone()).query(&query)
            })
            .await?;
        let wire: ExtentWire = decode(&body)?;
        Ok(wire
            .value_ranges
            .iter()
            .map(|r| r.values.len() as u32)
            .max()
            .unwrap_or(0))
    }

    pub async fn put(
        &self,
        id: &SpreadsheetId,
        range: &Range,
        block: &Block,
        mode: WriteMode,
    ) -> Result<u32, Error> {
        let a1 = range.to_string();
        let url = self.url(id, &["values", &a1]);
        let input = match mode {
            WriteMode::Raw => "RAW",
            WriteMode::UserEntered => "USER_ENTERED",
        };
        let payload = UpdateWire {
            range: &a1,
            major_dimension: "ROWS",
            values: block
                .rows()
                .map(|row| row.iter().map(CellOut::from).collect())
                .collect(),
        };
        let body = self
            .send("put", Scope::ReadWrite, |http| {
                http.request(Method::PUT, url.clone())
                    .query(&[("valueInputOption", input), ("fields", "updatedCells")])
                    .json(&payload)
            })
            .await?;
        let wire: UpdatedWire = decode(&body)?;
        Ok(wire.updated_cells)
    }

    /// `{base}/{id}/{segments..}`, each segment percent-encoded, so a tab title can never
    /// change the request path.
    fn url(&self, id: &SpreadsheetId, segments: &[&str]) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("an https base has path segments")
            .push(&id.to_string())
            .extend(segments);
        url
    }

    /// Sends with a fresh bearer token. A 5xx or a failed connection is retried with backoff.
    /// A quota refusal of a read asks again every `quota_poll`, or after Google's Retry-After if
    /// longer, for up to `quota_wait`, then fails saying when the minute ends. A refused write
    /// fails at once: `apply` has just compared the target, and waiting would widen the window
    /// in which an edit made elsewhere is overwritten, so the user proposes again instead.
    /// Every request peek makes is a read or an idempotent `values.update`, so a retry is safe.
    async fn send(
        &self,
        op: &'static str,
        scope: Scope,
        request: impl Fn(&reqwest::Client) -> RequestBuilder,
    ) -> Result<Vec<u8>, Error> {
        let mut attempt = 0;
        let mut waited = Duration::ZERO;
        loop {
            let token = self.tokens.bearer(scope).await?;
            let started = Instant::now();
            let sent = request(&self.http)
                .bearer_auth(token.expose_secret())
                .send()
                .await;
            let status = sent.as_ref().ok().map(|r| r.status().as_u16());
            let next = match sent {
                Ok(response) if response.status().is_success() => Next::Done(
                    net::read_capped(response, net::MAX_BODY, HOST)
                        .await
                        .map_err(Error::from),
                ),
                Ok(response) if response.status() == StatusCode::TOO_MANY_REQUESTS => {
                    let refused = match scope {
                        Scope::ReadOnly => self.reads_refused_since(started),
                        // Writes have their own quota, and a refused write never waits.
                        Scope::ReadWrite => started,
                    };
                    let wait =
                        retry_after(&response).map_or(self.quota_poll, |r| r.max(self.quota_poll));
                    if scope == Scope::ReadWrite || refused.elapsed() + wait > self.quota_wait {
                        let rest = QUOTA_WINDOW.saturating_sub(refused.elapsed());
                        Next::Done(Err(Error::QuotaExhausted {
                            scope,
                            retry_in: wait.max(rest).as_secs_f64().ceil() as u64,
                        }))
                    } else {
                        Next::Wait(wait)
                    }
                }
                Ok(response) if response.status().is_server_error() && attempt < RETRIES => {
                    Next::Backoff
                }
                Ok(response) => {
                    let status = response.status().as_u16();
                    let body = net::read_capped(response, net::MAX_ERROR_BODY, HOST)
                        .await
                        .unwrap_or_default();
                    Next::Done(Err(self.refusal(status, &body)))
                }
                Err(e) if attempt < RETRIES && (e.is_timeout() || e.is_connect()) => Next::Backoff,
                Err(e) => Next::Done(Err(NetError::from_reqwest(HOST, &e).into())),
            };
            #[cfg(test)]
            self.sent.lock().expect("sent lock").push(Sent {
                op,
                at: started,
                status,
                waited,
                took: started.elapsed(),
                bytes: match &next {
                    Next::Done(Ok(body)) => body.len(),
                    _ => 0,
                },
            });
            #[cfg(not(test))]
            let _ = (op, status, waited);
            waited = match next {
                Next::Done(done) => return done,
                Next::Backoff => {
                    attempt += 1;
                    self.delay(attempt - 1)
                }
                Next::Wait(wait) => wait,
            };
            tokio::time::sleep(waited).await;
        }
    }

    /// The start of the read quota's current run of refusals, which a refusal at `now` begins
    /// when none began within the minute, since Google's refusals end within it.
    fn reads_refused_since(&self, now: Instant) -> Instant {
        let mut since = self.reads_refused.lock().expect("refusal lock");
        match *since {
            Some(began) if began.elapsed() < QUOTA_WINDOW => began,
            _ => *since.insert(now),
        }
    }

    /// Exponential, with full jitter over the upper half so concurrent retries spread out.
    fn delay(&self, attempt: u32) -> Duration {
        let ceiling = self.backoff * 2u32.pow(attempt);
        ceiling / 2 + ceiling.mul_f64(fastrand::f64() / 2.0)
    }

    /// Keeps only Google's status code and error reason, never the message, which can quote
    /// the request.
    fn refusal(&self, status: u16, body: &[u8]) -> Error {
        let error = serde_json::from_slice::<ErrorWire>(body)
            .map(|w| w.error)
            .unwrap_or_default();
        let disabled = error
            .details
            .iter()
            .any(|d| d.reason.as_deref() == Some("SERVICE_DISABLED"));
        match status {
            403 if disabled => Error::ApiDisabled,
            403 | 404 => Error::NotShared {
                email: self.email().clone(),
            },
            _ => Error::Api {
                status,
                code: error
                    .status
                    .filter(|s| {
                        s.len() <= 40 && s.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
                    })
                    .unwrap_or_default(),
            },
        }
    }
}

fn render_option(render: Render) -> &'static str {
    match render {
        Render::Values => "UNFORMATTED_VALUE",
        Render::Formulas => "FORMULA",
    }
}

fn decode<'a, T: Deserialize<'a>>(body: &'a [u8]) -> Result<T, Error> {
    serde_json::from_slice(body).map_err(|_| Error::BadResponse)
}

/// An interior empty cell arrives as `""`, the same as a cell never written.
fn cells(row: Vec<Option<CellIn>>) -> Vec<Cell> {
    row.into_iter()
        .map(|cell| match cell {
            None => Cell::Empty,
            Some(CellIn::Bool(b)) => Cell::Bool(b),
            Some(CellIn::Number(n)) => Cell::Number(n),
            Some(CellIn::Text(t)) if t.is_empty() => Cell::Empty,
            Some(CellIn::Text(t)) => Cell::Text(t),
        })
        .collect()
}

#[derive(Deserialize)]
struct SpreadsheetWire {
    properties: TitleWire,
    #[serde(default)]
    sheets: Vec<SheetWire>,
}

#[derive(Deserialize)]
struct TitleWire {
    title: String,
}

#[derive(Deserialize)]
struct SheetWire {
    properties: SheetPropertiesWire,
}

/// Proto3 JSON may leave out zero values, so `sheetId` 0 and `index` 0 can be absent.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SheetPropertiesWire {
    #[serde(default)]
    sheet_id: i32,
    title: String,
    #[serde(default)]
    index: u32,
    sheet_type: Option<String>,
    grid_properties: Option<GridWire>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GridWire {
    #[serde(default)]
    row_count: u32,
    #[serde(default)]
    column_count: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchWire {
    #[serde(default)]
    value_ranges: Vec<RangeWire>,
}

#[derive(Deserialize)]
struct RangeWire {
    #[serde(default)]
    values: Vec<Vec<Option<CellIn>>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CellIn {
    Bool(bool),
    Number(f64),
    Text(String),
}

#[derive(Deserialize)]
struct FormatsWire {
    #[serde(default)]
    sheets: Vec<FormatSheetWire>,
}

#[derive(Deserialize)]
struct FormatSheetWire {
    properties: TitleWire,
    #[serde(default)]
    data: Vec<GridDataWire>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GridDataWire {
    #[serde(default)]
    start_column: u32,
    #[serde(default)]
    row_data: Vec<RowDataWire>,
}

#[derive(Deserialize)]
struct RowDataWire {
    #[serde(default)]
    values: Vec<CellFormatWire>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CellFormatWire {
    effective_format: Option<FormatWire>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FormatWire {
    number_format: Option<NumberFormatWire>,
}

#[derive(Deserialize)]
struct NumberFormatWire {
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExtentWire {
    #[serde(default)]
    value_ranges: Vec<RowsWire>,
}

#[derive(Deserialize)]
struct RowsWire {
    #[serde(default)]
    values: Vec<IgnoredAny>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateWire<'a> {
    range: &'a str,
    major_dimension: &'static str,
    values: Vec<Vec<CellOut<'a>>>,
}

/// An empty cell is written as `""`, which clears it. `null` would mean "leave unchanged".
#[derive(Serialize)]
#[serde(untagged)]
enum CellOut<'a> {
    Bool(bool),
    Number(f64),
    Text(&'a str),
}

impl<'a> From<&'a Cell> for CellOut<'a> {
    fn from(cell: &'a Cell) -> Self {
        match cell {
            Cell::Empty => CellOut::Text(""),
            Cell::Bool(b) => CellOut::Bool(*b),
            Cell::Number(n) => CellOut::Number(*n),
            Cell::Text(t) => CellOut::Text(t),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdatedWire {
    #[serde(default)]
    updated_cells: u32,
}

#[derive(Default, Deserialize)]
struct ErrorWire {
    #[serde(default)]
    error: ErrorBody,
}

#[derive(Default, Deserialize)]
struct ErrorBody {
    status: Option<String>,
    #[serde(default)]
    details: Vec<ErrorDetail>,
}

#[derive(Deserialize)]
struct ErrorDetail {
    reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::tests::test_key;
    use crate::engine::model::{CellRef, Col, Rect, Row};
    use serde_json::json;
    use wiremock::matchers::{body_json, header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const ID: &str = "1AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_abcd";
    const SHEET: &str = "/v4/spreadsheets/1AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_abcd";

    async fn google(server: &MockServer, ceiling: Scope) -> Google {
        let tokens = TokenSource::seeded(test_key(), ceiling, "test-token");
        Google::at(&format!("{}/v4/spreadsheets", server.uri()), tokens)
    }

    fn id() -> SpreadsheetId {
        SpreadsheetId::parse(ID).unwrap()
    }

    fn range(tab: &str, row: u32, col: u32, height: u32, width: u32) -> Range {
        Range {
            tab: TabTitle::new(tab),
            rect: Rect::new(
                CellRef {
                    row: Row(row),
                    col: Col(col),
                },
                height,
                width,
            )
            .unwrap(),
        }
    }

    /// The shape `spreadsheets.get` returns with the meta field mask: a chart sheet carries no
    /// grid, and the first tab's zero id and index are present.
    #[tokio::test]
    async fn meta_lists_grid_tabs_with_their_ids_and_grids() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(SHEET))
            .and(query_param("fields", META_FIELDS))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "properties": {"title": "Q3 Budget"},
                "sheets": [
                    {"properties": {"sheetId": 0, "title": "Accounts", "index": 0, "sheetType": "GRID",
                        "gridProperties": {"rowCount": 1000, "columnCount": 26}}},
                    {"properties": {"sheetId": 1873, "title": "Chart 1", "index": 1, "sheetType": "OBJECT"}},
                    {"properties": {"sheetId": 52, "title": "It's Q3", "index": 2, "sheetType": "GRID",
                        "gridProperties": {"rowCount": 166001, "columnCount": 8}}}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let meta = google(&server, Scope::ReadOnly)
            .await
            .meta(&id())
            .await
            .unwrap();
        assert_eq!(meta.title, "Q3 Budget");
        let tabs: Vec<_> = meta
            .tabs
            .iter()
            .map(|t| (t.id, t.title.as_str(), t.index, t.grid))
            .collect();
        assert_eq!(
            tabs,
            [
                (
                    TabId(0),
                    "Accounts",
                    0,
                    GridSize {
                        rows: 1000,
                        cols: 26
                    }
                ),
                (
                    TabId(52),
                    "It's Q3",
                    2,
                    GridSize {
                        rows: 166_001,
                        cols: 8
                    }
                ),
            ]
        );
    }

    /// Trailing cells and rows are left out by Google, interior blanks arrive as "", and
    /// a range with no values at all is an object without `values`.
    #[tokio::test]
    async fn batch_get_types_ragged_rows_in_request_order() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("{SHEET}/values:batchGet")))
            .and(query_param("valueRenderOption", "UNFORMATTED_VALUE"))
            .and(query_param("majorDimension", "ROWS"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "valueRanges": [
                    {"range": "'It''s Q3'!A1:C3", "values": [
                        ["Type", "Balance", "Active"],
                        ["Litigation", -50.5],
                        [],
                        ["", 0, true]
                    ]},
                    {"range": "'It''s Q3'!D1:D3"}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let ranges = [range("It's Q3", 0, 0, 4, 3), range("It's Q3", 0, 3, 3, 1)];
        let values = google(&server, Scope::ReadOnly)
            .await
            .get(&id(), &ranges, Render::Values)
            .await
            .unwrap();
        assert_eq!(
            values,
            [
                vec![
                    vec!["Type".into(), "Balance".into(), "Active".into()],
                    vec!["Litigation".into(), Cell::Number(-50.5)],
                    vec![],
                    vec![Cell::Empty, Cell::Number(0.0), Cell::Bool(true)],
                ],
                vec![],
            ]
        );
        let requests = server.received_requests().await.unwrap();
        let sent: Vec<String> = requests[0]
            .url
            .query_pairs()
            .filter(|(k, _)| k == "ranges")
            .map(|(_, v)| v.into_owned())
            .collect();
        assert_eq!(sent, ["'It''s Q3'!A1:C4", "'It''s Q3'!D1:D3"]);
    }

    #[tokio::test]
    async fn edit_targets_are_read_as_formulas() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("{SHEET}/values:batchGet")))
            .and(query_param("valueRenderOption", "FORMULA"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "valueRanges": [{"range": "'Accounts'!B2", "values": [["=SUM(A1:A3)"]]}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let values = google(&server, Scope::ReadOnly)
            .await
            .get(&id(), &[range("Accounts", 1, 1, 1, 1)], Render::Formulas)
            .await
            .unwrap();
        assert_eq!(values, [vec![vec![Cell::from("=SUM(A1:A3)")]]]);
    }

    /// Google's 429 for the per-user read quota, as it arrives: no Retry-After header.
    fn quota_refusal() -> ResponseTemplate {
        ResponseTemplate::new(429).set_body_json(json!({
            "error": {"code": 429, "status": "RESOURCE_EXHAUSTED",
                "message": "Quota exceeded for quota metric 'Read requests'",
                "details": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo",
                    "reason": "RATE_LIMIT_EXCEEDED",
                    "metadata": {"quota_limit": "ReadRequestsPerMinutePerUser",
                        "quota_limit_value": "60"}}]}
        }))
    }

    #[tokio::test]
    async fn a_quota_refusal_asks_again_until_the_quota_reopens() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(quota_refusal())
            .up_to_n_times(2)
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "properties": {"title": "Q3 Budget"}, "sheets": []
            })))
            .expect(1)
            .mount(&server)
            .await;
        let g = google(&server, Scope::ReadOnly).await;
        assert_eq!(g.meta(&id()).await.unwrap().title, "Q3 Budget");
        let waits: Vec<_> = g.sent().iter().map(|s| s.waited).collect();
        assert_eq!(waits, [Duration::ZERO, g.quota_poll, g.quota_poll]);
    }

    /// The call gives up `quota_wait` after the first refusal, and Google's refusals end within
    /// the minute that began then.
    #[tokio::test]
    async fn a_refusal_that_outlasts_the_wait_says_when_the_minute_ends() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(quota_refusal())
            .mount(&server)
            .await;
        let g = google(&server, Scope::ReadOnly).await;
        let err = g.meta(&id()).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Google read quota exhausted; retry in ~60 s"
        );
        let asked = g.sent().len() as u32;
        assert!(
            (2..=g.quota_wait.as_millis() as u32 / g.quota_poll.as_millis() as u32 + 1)
                .contains(&asked),
            "asked {asked} times"
        );
    }

    /// One tool call sends several requests. Once the first has waited `quota_wait`, the next
    /// one refused in the same minute fails at once rather than waiting again.
    #[tokio::test]
    async fn the_requests_of_one_call_share_one_wait() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(quota_refusal())
            .mount(&server)
            .await;
        let g = google(&server, Scope::ReadOnly).await;
        g.meta(&id()).await.unwrap_err();
        let first = g.sent().len();
        assert!(first >= 2, "the first request waited: asked {first} times");
        let err = g.meta(&id()).await.unwrap_err();
        assert_eq!(g.sent().len() - first, 1, "the second request asked once");
        assert!(
            matches!(err, Error::QuotaExhausted { retry_in, .. } if (59..=60).contains(&retry_in)),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_retry_after_past_the_wait_fails_at_once_with_it() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(quota_refusal().insert_header("retry-after", "120"))
            .expect(1)
            .mount(&server)
            .await;
        let err = google(&server, Scope::ReadOnly)
            .await
            .meta(&id())
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Google read quota exhausted; retry in ~120 s"
        );
    }

    /// Waiting would stretch the time between `apply`'s compare and its write.
    #[tokio::test]
    async fn a_refused_write_fails_at_once() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(quota_refusal())
            .expect(1)
            .mount(&server)
            .await;
        let block = Block::from_rows(vec![vec!["x".into()]]).unwrap();
        let err = google(&server, Scope::ReadWrite)
            .await
            .put(
                &id(),
                &range("Accounts", 1, 0, 1, 1),
                &block,
                WriteMode::Raw,
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Google write quota exhausted; retry in ~60 s"
        );
    }

    #[tokio::test]
    async fn retries_stop_and_report_googles_status_code_only() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({
                "error": {"code": 503, "status": "UNAVAILABLE", "message": "secret-ish detail"}
            })))
            .expect(u64::from(RETRIES) + 1)
            .mount(&server)
            .await;
        let err = google(&server, Scope::ReadOnly)
            .await
            .meta(&id())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Api { status: 503, ref code, .. } if code == "UNAVAILABLE"));
        assert!(!err.to_string().contains("secret-ish"), "{err}");
    }

    #[tokio::test]
    async fn forbidden_and_missing_sheets_name_the_service_account() {
        for status in [403, 404] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                    "error": {"code": status, "status": "PERMISSION_DENIED",
                        "message": "The caller does not have permission"}
                })))
                .expect(1)
                .mount(&server)
                .await;
            let err = google(&server, Scope::ReadOnly)
                .await
                .meta(&id())
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                "spreadsheet not shared with peek-bot@acme-prod.iam.gserviceaccount.com (or it \
                 does not exist). Share it from the Sheets UI",
                "{status}"
            );
        }
    }

    #[tokio::test]
    async fn a_disabled_sheets_api_says_to_enable_it() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": {"code": 403, "status": "PERMISSION_DENIED",
                    "message": "Google Sheets API has not been used in project 1 before or it is disabled.",
                    "details": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo",
                        "reason": "SERVICE_DISABLED", "domain": "googleapis.com"}]}
            })))
            .mount(&server)
            .await;
        let err = google(&server, Scope::ReadOnly)
            .await
            .meta(&id())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::ApiDisabled), "{err}");
    }

    /// Rows 2-6 of two tabs. Empty cells come back as `{}`, and a tab's first column index is
    /// left out when it is 0.
    #[tokio::test]
    async fn date_columns_come_from_number_format_types() {
        let server = MockServer::start().await;
        let fmt = |t: &str| json!({"effectiveFormat": {"numberFormat": {"type": t}}});
        Mock::given(method("GET"))
            .and(path(SHEET))
            .and(query_param("fields", FORMAT_FIELDS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "sheets": [
                    {"properties": {"title": "Accounts"}, "data": [{"rowData": [
                        {"values": [fmt("NUMBER"), fmt("DATE"), {}, fmt("TEXT")]},
                        {"values": [{}, {}, fmt("DATE_TIME"), {}, fmt("TIME")]}
                    ]}]},
                    {"properties": {"title": "Notes"}, "data": [{}]}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let g = google(&server, Scope::ReadOnly).await;
        let ranges = [range("Accounts", 1, 0, 5, 26), range("Notes", 1, 0, 5, 26)];
        let dates = g.date_columns(&id(), &ranges).await.unwrap();
        assert_eq!(dates, [vec![Col(1), Col(2), Col(4)], vec![]]);
    }

    /// The longest range's rows count, and a range with no values is an object without them.
    #[tokio::test]
    async fn the_extent_counts_rows_through_the_last_filled_one() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("{SHEET}/values:batchGet")))
            .and(query_param("fields", "valueRanges.values"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "valueRanges": [
                    {"values": [["x"], [], ["", "", "y", {"unexpected": "shape"}]]},
                    {},
                    {"values": [[1]]}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let g = google(&server, Scope::ReadOnly).await;
        let ranges = [
            range("Accounts", 7, 0, 993, 2),
            range("Accounts", 7, 4, 993, 1),
            range("Accounts", 7, 6, 993, 20),
        ];
        assert_eq!(g.extent(&id(), &ranges).await.unwrap(), 3);
        let sent: Vec<String> = server.received_requests().await.unwrap()[0]
            .url
            .query_pairs()
            .filter(|(k, _)| k == "ranges")
            .map(|(_, v)| v.into_owned())
            .collect();
        assert_eq!(
            sent,
            [
                "'Accounts'!A8:B1000",
                "'Accounts'!E8:E1000",
                "'Accounts'!G8:Z1000"
            ]
        );
    }

    #[tokio::test]
    async fn values_are_written_raw_and_formulas_user_entered() {
        let server = MockServer::start().await;
        let target = range("It's Q3", 1, 1, 1, 3);
        Mock::given(method("PUT"))
            .and(path(format!("{SHEET}/values/'It''s%20Q3'!B2:D2")))
            .and(query_param("valueInputOption", "RAW"))
            .and(header("authorization", "Bearer test-token"))
            .and(body_json(json!({
                "range": "'It''s Q3'!B2:D2",
                "majorDimension": "ROWS",
                "values": [["=SUM(A1)", "", 5.0]]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"updatedCells": 3})))
            .expect(1)
            .mount(&server)
            .await;
        let block =
            Block::from_rows(vec![vec!["=SUM(A1)".into(), Cell::Empty, 5.0.into()]]).unwrap();
        let g = google(&server, Scope::ReadWrite).await;
        assert_eq!(
            g.put(&id(), &target, &block, WriteMode::Raw).await.unwrap(),
            3
        );

        let cell = range("It's Q3", 1, 1, 1, 1);
        Mock::given(method("PUT"))
            .and(path(format!("{SHEET}/values/'It''s%20Q3'!B2")))
            .and(query_param("valueInputOption", "USER_ENTERED"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"updatedCells": 1})))
            .expect(1)
            .mount(&server)
            .await;
        let formula = crate::engine::model::Formula::parse("=SUM(A1)")
            .unwrap()
            .into_block();
        assert_eq!(
            g.put(&id(), &cell, &formula, WriteMode::UserEntered)
                .await
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn a_read_only_backend_never_sends_a_write() {
        let server = MockServer::start().await;
        let g = google(&server, Scope::ReadOnly).await;
        let block = Block::from_rows(vec![vec!["x".into()]]).unwrap();
        let err = g
            .put(
                &id(),
                &range("Accounts", 1, 0, 1, 1),
                &block,
                WriteMode::Raw,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Auth(_)), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
