//! One box looked up in a node's mempool: does a pending transaction spend
//! it, and does one create it.
//!
//! The Rust node filters `/api/v1/mempool/transactions?box={id}` from 0.19.
//! Older versions can ignore the filter and serve `/api/v1/mempool/by-box-id/{id}`
//! instead. The Scala-compatible by-id routes need a second check for boxes
//! created in the pool. Every node lists its pool at `/transactions/unconfirmed`.
//!
//! So each question goes to the routes in order, and only the node's own
//! answer counts: a route that does not answer is passed over, never read as
//! "nothing pending". The last resort reads the whole mempool, requiring two
//! matching passes for a paged list. If that fails the lookup fails. Which route a node
//! answers on is worked out once and remembered for that node.

use super::*;
use std::collections::HashMap;

/// Where a node answers "does a pending transaction spend this box?".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpendRoute {
    /// `GET /transactions/unconfirmed/inputs/byBoxId/{id}` (Scala nodes).
    InputsByBoxId,
    /// `GET /api/v1/mempool/by-box-id/{id}`: the Rust node's own API up to
    /// 0.18. Answers `410 moved` or 404 from 0.19 on.
    Native,
    /// `GET /api/v1/mempool/transactions?box={id}`: the Rust node's own API
    /// from 0.19 on. A node that does not know the `box` filter (0.18) lists
    /// its whole pool instead, so a listed transaction only counts once its
    /// own detail shows it spends the box.
    NativeTransactions,
    /// The whole of `GET /transactions/unconfirmed`, read until two passes
    /// agree.
    WholeMempool,
}

/// Where a node answers "which pending transaction creates this box?". The
/// Rust node's own API has no lookup for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputRoute {
    /// `GET /transactions/unconfirmed/outputs/byBoxId/{id}` (Scala nodes).
    OutputsByBoxId,
    /// The whole of `GET /transactions/unconfirmed`, read until two passes
    /// agree.
    WholeMempool,
}

#[derive(Debug, Clone, Copy, Default)]
struct Routes {
    spends: Option<SpendRoute>,
    outputs: Option<OutputRoute>,
}

/// The routes each node answered on, by node URL.
fn learned() -> &'static Mutex<HashMap<String, Routes>> {
    static LEARNED: OnceLock<Mutex<HashMap<String, Routes>>> = OnceLock::new();
    LEARNED.get_or_init(Default::default)
}

/// Forget which routes the node at `node_url` answers mempool lookups on, so
/// the next lookup works them out again: for a node whose software changed
/// under the same address, and for tests that reuse a port.
#[doc(hidden)]
pub fn forget_mempool_routes(node_url: &str) {
    if let Ok(url) = reqwest::Url::parse(node_url) {
        recover(learned().lock()).remove(url.as_str());
    }
}

/// One route's answer about one box.
enum ById<T> {
    /// The node answered.
    Answer(T),
    /// The route is not served here, so nothing was learned about the box: a
    /// 404 without the node's not-found error (the Rust node, or a proxy), a
    /// 403 (a proxy shutting the path), 405 or 501, the Rust node's 409 for a
    /// mempool it cannot filter, or a success that is not the node's JSON.
    Unserved(String),
}

const NO_ENDPOINT: &str = "The requested resource/endpoint could not be found.";

/// Scala uses HTTP 400 for an unknown route. A bad box id or a refused
/// filter is also a 400, so only this exact error permits a fallback.
fn unknown_endpoint(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body).is_ok_and(|error| {
        error["error"] == 400 && error["reason"] == "bad.request" && error["detail"] == NO_ENDPOINT
    })
}

/// Both nodes return a null detail for missing pool entries. The Rust
/// node names the UTXO miss explicitly. Other details can mean that the
/// endpoint itself is missing.
fn is_not_found(status: u16, body: &str) -> bool {
    status == 404
        && serde_json::from_str::<serde_json::Value>(body).is_ok_and(|error| {
            error["error"] == 404
                && error["reason"] == "not-found"
                && (error["detail"].is_null() || error["detail"] == "utxo box not found")
        })
}

/// An error status from a by-id route: a route not served here, or a failure
/// that says nothing about the route, which fails the lookup.
fn unserved_or_failed<T>(status: u16, body: &str, what: &str) -> Result<ById<T>, String> {
    match status {
        400 if unknown_endpoint(body) => Ok(ById::Unserved(format!("{what}: {NO_ENDPOINT}"))),
        400 => Err(format!("{what} refused (400): {body}")),
        403 | 404 | 405 | 410 | 501 => Ok(ById::Unserved(format!("{what}: {status}{}", excerpt(body)))),
        _ => Err(format!("{what} failed ({status}): {body}")),
    }
}

#[derive(Deserialize)]
struct NativePage {
    items: Vec<serde_json::Value>,
    page: serde_json::Value,
}

#[derive(Deserialize)]
struct NativeDetail {
    tx_id: String,
    input_count: Option<usize>,
    inputs: Vec<NativeInput>,
}

#[derive(Deserialize)]
struct NativeInput {
    box_id: String,
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn excerpt(body: &str) -> String {
    let body = body.trim();
    if body.is_empty() {
        " with no body".into()
    } else {
        format!(" {}", body.chars().take(120).collect::<String>())
    }
}

/// A success that is not the node's JSON, or JSON about another box.
fn read_box_answer<T>(
    status: u16,
    body: &str,
    box_id: &str,
    what: &str,
    found: impl FnOnce(serde_json::Value) -> T,
) -> Result<ById<T>, String> {
    let Ok(answer) = serde_json::from_str::<serde_json::Value>(body.trim()) else {
        return Ok(ById::Unserved(format!("{what}: {status}{}", excerpt(body))));
    };
    if answer.is_null() {
        return Ok(ById::Unserved(format!("{what}: null response")));
    }
    match answer["boxId"].as_str() {
        Some(id) if id.eq_ignore_ascii_case(box_id) => Ok(ById::Answer(found(answer))),
        _ => Err(format!("{what} for {box_id} answered about something else")),
    }
}

/// Every transaction in a whole-mempool read names its inputs and outputs by
/// box id; one that does not could hide the spend a lookup is asking about.
pub(super) fn check_listed(txs: &[serde_json::Value]) -> Result<(), String> {
    let named = |list: &serde_json::Value| {
        list.as_array()
            .is_some_and(|boxes| boxes.iter().all(|b| b["boxId"].as_str().is_some_and(|id| !id.trim().is_empty())))
    };
    match txs.iter().all(|tx| {
        tx["id"].as_str().is_some_and(|id| !id.trim().is_empty())
            && tx["inputs"].as_array().is_some_and(|inputs| !inputs.is_empty())
            && named(&tx["inputs"])
            && named(&tx["outputs"])
    }) {
        true => Ok(()),
        false => Err("Mempool listing has a transaction without its box ids".into()),
    }
}

fn spends_in(txs: &[serde_json::Value], box_id: &str) -> bool {
    txs.iter()
        .flat_map(|tx| tx["inputs"].as_array().into_iter().flatten())
        .any(|input| {
            input["boxId"]
                .as_str()
                .is_some_and(|id| id.eq_ignore_ascii_case(box_id))
        })
}

fn created_in(txs: &[serde_json::Value], box_id: &str) -> Option<serde_json::Value> {
    txs.iter()
        .flat_map(|tx| tx["outputs"].as_array().into_iter().flatten())
        .find(|output| {
            output["boxId"]
                .as_str()
                .is_some_and(|id| id.eq_ignore_ascii_case(box_id))
        })
        .cloned()
}

impl ErgoNodeClient {
    fn routes_key(&self) -> String {
        self.inner.url.as_str().to_string()
    }

    fn routes(&self) -> Routes {
        recover(learned().lock())
            .get(&self.routes_key())
            .copied()
            .unwrap_or_default()
    }

    fn learn(&self, update: impl FnOnce(&mut Routes)) {
        update(recover(learned().lock()).entry(self.routes_key()).or_default());
    }

    /// The route this node answers spend lookups on, once worked out.
    pub fn spend_route(&self) -> Option<SpendRoute> {
        self.routes().spends
    }

    /// The route this node answers pending-output lookups on, once worked out.
    pub fn output_route(&self) -> Option<OutputRoute> {
        self.routes().outputs
    }

    async fn get_text(&self, endpoint: &str) -> Result<(u16, String), String> {
        let response = self
            .inner
            .send_get_req(endpoint)
            .await
            .map_err(|e| format!("Node request: {e}"))?;
        let status = response.status().as_u16();
        let text = response.text().await.map_err(|e| format!("Read: {e}"))?;
        Ok((status, text))
    }

    /// The node's whole mempool, read once per check (see
    /// [`Self::pending_complete`]).
    async fn whole_mempool<'a>(
        &self,
        whole: &'a mut Option<Vec<serde_json::Value>>,
    ) -> Result<&'a [serde_json::Value], String> {
        if whole.is_none() {
            *whole = Some(self.pending_complete(Pending::All).await?);
        }
        Ok(whole.as_deref().unwrap_or_default())
    }

    /// Whether a transaction in the node's mempool already spends `box_id`.
    ///
    /// A spend that pays no change back can be missing from the wallet's
    /// script listings. In particular, check all unconfirmed outputs by id
    /// before offering them as inputs.
    ///
    /// Only the node's own answer counts (see the module notes): a node that
    /// answers on none of the routes is an error, never "not spent".
    pub async fn mempool_spends(&self, box_id: &str) -> Result<bool, String> {
        self.spend_lookup(box_id, &mut None).await
    }

    /// [`Self::mempool_spends`], reading the whole mempool into `whole` when
    /// it comes to that, or reusing the read already there.
    async fn spend_lookup(
        &self,
        box_id: &str,
        whole: &mut Option<Vec<serde_json::Value>>,
    ) -> Result<bool, String> {
        let cached = self.routes().spends;
        if let Some(route) = cached {
            match self.spends_on(route, box_id, whole).await? {
                ById::Answer(spent) => return Ok(spent),
                ById::Unserved(why) => {
                    tracing::warn!("{} no longer answers on {route:?}: {why}", self.routes_key());
                    self.learn(|r| r.spends = None);
                }
            }
        }
        // In order. A failure stops here: it says nothing about which route
        // the node serves, so nothing is learned from it.
        let mut passed = Vec::new();
        // The Rust node's own routes first: its Scala-compatible by-id route
        // answers "not found" for a box that a pool transaction created and
        // another one spends, which would read as "not spent".
        for route in [
            SpendRoute::NativeTransactions,
            SpendRoute::Native,
            SpendRoute::InputsByBoxId,
            SpendRoute::WholeMempool,
        ] {
            if Some(route) == cached {
                continue;
            }
            match self.spends_on(route, box_id, whole).await? {
                ById::Answer(spent) => {
                    self.learn(|r| r.spends = Some(route));
                    return Ok(spent);
                }
                ById::Unserved(why) => passed.push(why),
            }
        }
        Err(format!(
            "the node answers no lookup of pending spends: {}",
            passed.join("; ")
        ))
    }

    async fn spends_on(
        &self,
        route: SpendRoute,
        box_id: &str,
        whole: &mut Option<Vec<serde_json::Value>>,
    ) -> Result<ById<bool>, String> {
        match route {
            SpendRoute::InputsByBoxId => {
                let what = "Mempool input lookup";
                // Scala looks the box up in the confirmed state and drops it
                // when it is not there, so a box that one pool transaction
                // created and another spends is "not found" here. First ask
                // whether the box is an unconfirmed output (the usual answer,
                // a clear not-found, costs one request more); asking in this
                // order leaves no moment in which the creator can be
                // confirmed between the two questions.
                let (status, body) = self
                    .get_text(&format!("/transactions/unconfirmed/outputs/byBoxId/{box_id}"))
                    .await?;
                if status == 200
                    && serde_json::from_str::<serde_json::Value>(&body).is_ok_and(|answer| {
                        answer["boxId"]
                            .as_str()
                            .is_some_and(|id| id.eq_ignore_ascii_case(box_id))
                    })
                {
                    let txs = self.whole_mempool(whole).await?;
                    return Ok(ById::Answer(spends_in(txs, box_id)));
                }
                if !is_not_found(status, &body) {
                    // No clear answer about the box: this route does not tell.
                    return Ok(ById::Unserved(format!(
                        "{what}: outputs lookup {status}{}",
                        excerpt(&body)
                    )));
                }
                let (status, body) = self
                    .get_text(&format!("/transactions/unconfirmed/inputs/byBoxId/{box_id}"))
                    .await?;
                if is_not_found(status, &body) {
                    return Ok(ById::Answer(false));
                }
                if !(200..300).contains(&status) {
                    return unserved_or_failed(status, &body, what);
                }
                read_box_answer(status, &body, box_id, what, |_| true)
            }
            SpendRoute::Native | SpendRoute::NativeTransactions => {
                self.native_spends(route, box_id).await
            }
            SpendRoute::WholeMempool => {
                let txs = self.whole_mempool(whole).await?;
                Ok(ById::Answer(spends_in(txs, box_id)))
            }
        }
    }

    /// Both native listings use the same page and detail formats. A node
    /// may ignore the new filter and list unrelated transactions.
    /// Only the inputs of the listed transaction can establish a spend.
    async fn native_spends(&self, route: SpendRoute, box_id: &str) -> Result<ById<bool>, String> {
        let id = box_id.to_ascii_lowercase();
        let filtered = route == SpendRoute::NativeTransactions;
        let (what, endpoint) = if filtered {
            (
                "Native mempool transactions lookup",
                format!("/api/v1/mempool/transactions?box={id}&limit=1"),
            )
        } else {
            ("Native mempool lookup", format!("/api/v1/mempool/by-box-id/{id}"))
        };
        let (status, body) = self.get_text(&endpoint).await?;
        match status {
            200 => {}
            409 => return Ok(ById::Unserved(format!("{what}: filtering is not wired"))),
            _ => return unserved_or_failed(status, &body, what),
        }
        let Ok(NativePage { items, page }) = serde_json::from_str(&body) else {
            return Ok(ById::Unserved(format!("{what}: 200{}", excerpt(&body))));
        };
        if !filtered && items.len() > 20 {
            return Err(format!("{what} for {box_id} listed {} transactions", items.len()));
        }
        for item in &items {
            let Some(tx_id) = item["tx_id"].as_str().filter(|t| is_hex64(t)) else {
                return Err(format!("{what}: a listed transaction has no id"));
            };
            let (status, body) = self
                .get_text(&format!("/api/v1/mempool/transactions/{tx_id}"))
                .await?;
            if status != 200 {
                // A proxy can refuse this path, or the transaction can leave
                // between the reads. Only another route can answer then.
                return unserved_or_failed(status, &body, "Native mempool transaction detail");
            }
            let detail: NativeDetail = serde_json::from_str(&body)
                .map_err(|_| format!("{what}: detail of {tx_id} is not readable"))?;
            if !detail.tx_id.eq_ignore_ascii_case(tx_id)
                || detail.inputs.is_empty()
                || detail.input_count.is_some_and(|n| n != detail.inputs.len())
                || detail.inputs.iter().any(|i| !is_hex64(&i.box_id))
            {
                return Err(format!("{what}: invalid transaction detail for {tx_id}"));
            }
            if detail.inputs.iter().any(|i| i.box_id.eq_ignore_ascii_case(&id)) {
                return Ok(ById::Answer(true));
            }
            if filtered {
                // Do not scan a node's entire pool if it ignored `box`.
                break;
            }
        }
        if !items.is_empty() {
            return Ok(ById::Unserved(format!(
                "{what}: no listed transaction spends the box"
            )));
        }
        // Absence counts only at the end of a complete page. Older nodes
        // need not send has_more, but do send a null cursor on the last page.
        if page.get("next_cursor") != Some(&serde_json::Value::Null)
            || page
                .get("has_more")
                .is_some_and(|more| more.as_bool() != Some(false))
        {
            return Err(format!("{what} for {box_id}: incomplete page or more to come"));
        }
        Ok(ById::Answer(false))
    }

    /// The pending output `box_id`, as the node lists it, or `None` when no
    /// pending transaction creates it.
    async fn output_lookup(
        &self,
        box_id: &str,
        whole: &mut Option<Vec<serde_json::Value>>,
    ) -> Result<Option<serde_json::Value>, String> {
        if let Some(route) = self.routes().outputs {
            match self.outputs_on(route, box_id, whole).await? {
                ById::Answer(output) => return Ok(output),
                ById::Unserved(why) => {
                    tracing::warn!("{} no longer answers on {route:?}: {why}", self.routes_key());
                    self.learn(|r| r.outputs = None);
                }
            }
        }
        let mut passed = Vec::new();
        for route in [OutputRoute::OutputsByBoxId, OutputRoute::WholeMempool] {
            match self.outputs_on(route, box_id, whole).await? {
                ById::Answer(output) => {
                    self.learn(|r| r.outputs = Some(route));
                    return Ok(output);
                }
                ById::Unserved(why) => passed.push(why),
            }
        }
        Err(format!(
            "the node answers no lookup of pending outputs: {}",
            passed.join("; ")
        ))
    }

    async fn outputs_on(
        &self,
        route: OutputRoute,
        box_id: &str,
        whole: &mut Option<Vec<serde_json::Value>>,
    ) -> Result<ById<Option<serde_json::Value>>, String> {
        match route {
            OutputRoute::OutputsByBoxId => {
                let what = "Mempool output lookup";
                let (status, body) = self
                    .get_text(&format!("/transactions/unconfirmed/outputs/byBoxId/{box_id}"))
                    .await?;
                if is_not_found(status, &body) {
                    return Ok(ById::Answer(None));
                }
                if !(200..300).contains(&status) {
                    return unserved_or_failed(status, &body, what);
                }
                read_box_answer(status, &body, box_id, what, Some)
            }
            OutputRoute::WholeMempool => {
                let txs = self.whole_mempool(whole).await?;
                Ok(ById::Answer(created_in(txs, box_id)))
            }
        }
    }

    /// [`Self::mempool_spends`] for each of `ids`, at most `concurrency`
    /// lookups at a time. Only the first [`UNCONFIRMED_CHECKS`] ids (sorted)
    /// are looked up; the rest are absent from the answer, as is any lookup
    /// that could not run. On a node answered from its whole mempool, one
    /// read of it answers them all.
    pub async fn mempool_spends_each(
        &self,
        mut ids: Vec<String>,
        concurrency: usize,
    ) -> HashMap<String, Result<bool, String>> {
        ids.sort();
        ids.dedup();
        ids.truncate(UNCONFIRMED_CHECKS);
        let mut answers = HashMap::new();
        let Some((first, rest)) = ids.split_first() else {
            return answers;
        };
        // The first lookup works out the route if it is not known yet.
        let mut whole = None;
        let answer = self.spend_lookup(first, &mut whole).await;
        let failed = answer.as_ref().err().cloned();
        answers.insert(first.clone(), answer);
        // The by-id route can also need the whole pool for a pending
        // output. Reuse that snapshot for this batch only.
        if let Some(txs) = &whole {
            for id in rest {
                answers.insert(id.clone(), Ok(spends_in(txs, id)));
            }
            return answers;
        }
        match self.routes().spends {
            // No route answered: the rest would fail the same way.
            None | Some(SpendRoute::WholeMempool) => {
                let why = failed.unwrap_or_else(|| "no lookup of pending spends answered".into());
                for id in rest {
                    answers.insert(id.clone(), Err(why.clone()));
                }
            }
            Some(_) => {
                for chunk in rest.chunks(concurrency.max(1)) {
                    let mut lookups = tokio::task::JoinSet::new();
                    for id in chunk {
                        let (client, id) = (self.clone(), id.clone());
                        lookups.spawn(async move {
                            let spent = client.mempool_spends(&id).await;
                            (id, spent)
                        });
                    }
                    while let Some(done) = lookups.join_next().await {
                        if let Ok((id, spent)) = done {
                            answers.insert(id, spent);
                        }
                    }
                }
            }
        }
        answers
    }

    /// Where `box_id` stands: spent by a pending transaction, in the confirmed
    /// UTXO set, created by a pending transaction (with the box, so its owner
    /// can be told), or none of these — spent in a block, or never existed.
    /// A route that does not answer is never read as "none of these".
    pub async fn box_status(&self, box_id: &str) -> Result<BoxStatus, String> {
        let mut whole = None;
        if self.spend_lookup(box_id, &mut whole).await? {
            return Ok(BoxStatus::SpentInMempool);
        }
        let what = "UTXO lookup";
        let (status, body) = self.get_text(&format!("/utxo/byId/{box_id}")).await?;
        if !is_not_found(status, &body) {
            if !(200..300).contains(&status) {
                return Err(format!("{what} failed ({status}): {}", body.trim()));
            }
            return match read_box_answer(status, &body, box_id, what, |_| true)? {
                ById::Answer(true) => Ok(BoxStatus::Confirmed),
                _ => Err(format!("{what} for {box_id} gave no box: {}", body.trim())),
            };
        }
        Ok(match self.output_lookup(box_id, &mut whole).await? {
            Some(output) => BoxStatus::Unconfirmed(output),
            None => BoxStatus::Unknown,
        })
    }
}

/// Live check against real nodes: `cargo test -p wallet-net --lib live_spend_routes -- --ignored --nocapture`
/// with `ARGUS_LIVE_NODES=host:port,host:port` (read only, GET requests).
#[cfg(test)]
mod live_tests {
    use super::*;

    fn client(addr: &str) -> ErgoNodeClient {
        let (host, port) = addr.rsplit_once(':').unwrap();
        ErgoNodeClient {
            inner: Arc::new(crate::node_interface::NodeInterface::new_without_probe("", host, port).unwrap()),
            url: String::new(),
        }
    }

    #[tokio::test]
    #[ignore = "needs ARGUS_LIVE_NODES"]
    async fn live_spend_routes() {
        let Ok(nodes) = std::env::var("ARGUS_LIVE_NODES") else { return };
        let clients: Vec<(String, ErgoNodeClient)> =
            nodes.split(',').map(|a| (a.to_string(), client(a))).collect();
        // Alternate between the nodes: what one learns must not leak into the other.
        for round in 0..2 {
            for (addr, c) in &clients {
                let (_, list) = c.get_text("/api/v1/mempool/transactions?limit=5").await.unwrap();
                let list: serde_json::Value = serde_json::from_str(&list).unwrap();
                let id = list["items"][0]["tx_id"].as_str().unwrap().to_string();
                let (_, d) = c.get_text(&format!("/api/v1/mempool/transactions/{id}")).await.unwrap();
                let d: serde_json::Value = serde_json::from_str(&d).unwrap();
                let input = d["inputs"][0]["box_id"].as_str().unwrap().to_string();
                let output = d["outputs"][0]["box_id"].as_str().unwrap().to_string();
                let unknown = "0f".repeat(32);
                // A box that one pool transaction created and another spends.
                let mut chained = unknown.clone();
                let (_, all) = c.get_text("/api/v1/mempool/transactions?limit=200").await.unwrap();
                let all: serde_json::Value = serde_json::from_str(&all).unwrap();
                'find: for item in all["items"].as_array().unwrap() {
                    if item["parents_in_pool"].as_u64().unwrap_or(0) == 0 { continue; }
                    let (_, d) = c.get_text(&format!("/api/v1/mempool/transactions/{}", item["tx_id"].as_str().unwrap())).await.unwrap();
                    let d: serde_json::Value = serde_json::from_str(&d).unwrap();
                    for i in d["inputs"].as_array().unwrap() {
                        let b = i["box_id"].as_str().unwrap();
                        if c.get_text(&format!("/transactions/unconfirmed/outputs/byBoxId/{b}")).await.unwrap().0 == 200 {
                            chained = b.to_string();
                            break 'find;
                        }
                    }
                }
                println!("{addr} chained box found: {}", chained != unknown);
                // Ground truth: the whole pool, read until two passes agree.
                let truth = |b: &String| {
                    let b = b.clone();
                    async move { c.spends_on(SpendRoute::WholeMempool, &b, &mut None).await }
                };
                let mut wants = Vec::new();
                for b in [&input, &output, &unknown, &chained] {
                    match truth(b).await {
                        Ok(ById::Answer(t)) => wants.push(t),
                        _ => panic!("no ground truth from {addr}"),
                    }
                }
                println!("{addr} ground truth input/output/unknown/chained: {wants:?}");
                for route in [
                    SpendRoute::InputsByBoxId,
                    SpendRoute::NativeTransactions,
                    SpendRoute::Native,
                    SpendRoute::WholeMempool,
                ] {
                    let mut got = Vec::new();
                    for (what, b, want) in [("input", &input, wants[0]), ("output", &output, wants[1]), ("unknown", &unknown, wants[2]), ("chained", &chained, wants[3])] {
                        let r = c.spends_on(route, b, &mut None).await;
                        let shown = match &r {
                            Ok(ById::Answer(s)) => {
                                assert_eq!(*s, want, "{addr} {route:?} {what}");
                                format!("{what}={s}")
                            }
                            Ok(ById::Unserved(why)) => format!("{what}=unserved({})", why.chars().take(40).collect::<String>()),
                            Err(e) => format!("{what}=ERR({})", e.chars().take(60).collect::<String>()),
                        };
                        got.push(shown);
                    }
                    println!("round {round} {addr} {route:?}: {}", got.join(" "));
                }
                // The full lookup, which learns a route per node.
                for (b, want) in [(&input, wants[0]), (&output, wants[1]), (&unknown, wants[2]), (&chained, wants[3])] {
                    assert_eq!(c.mempool_spends(b).await, Ok(want), "{addr} learned lookup");
                }
                assert_eq!(c.box_status(&unknown).await, Ok(BoxStatus::Unknown), "{addr}");
                println!("round {round} {addr} learned {:?}", c.spend_route());
            }
        }
    }
}
