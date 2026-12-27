use maud::{DOCTYPE, Html, html};
use sneed::RoTxn;

use crate::{
    chain::{self, Chain},
    types::{
        Amount, BlockHash, Body, Coinbase, TICKER, Transaction, Txid,
        Withdrawal,
    },
};

const PAGE_LEN: u32 = 20;

const CSS: &str = "
  :root { color-scheme: light dark; --bg: #f6f6f9; --card: #fff; --fg: #22222c; --dim: #6a6a7a; --line: #e2e2ea; --accent: #6440c8; }
  @media (prefers-color-scheme: dark) { :root { --bg: #131318; --card: #1c1c23; --fg: #dedee6; --dim: #9292a2; --line: #2e2e39; --accent: #b39dff; } }
  * { box-sizing: border-box; }
  body { font: 15px/1.5 system-ui, sans-serif; max-width: 1000px; margin: 0 auto; padding: 16px 16px 48px; background: var(--bg); color: var(--fg); }
  header { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 8px 16px; margin-bottom: 20px; }
  h1 { font-size: 22px; margin: 0; }
  h1 a { color: inherit; }
  h2, h3 { font-size: 17px; margin: 28px 0 8px; }
  h2::first-letter, h3::first-letter { text-transform: uppercase; }
  a { color: var(--accent); text-decoration: none; }
  a:hover { text-decoration: underline; }
  form { display: flex; gap: 6px; flex: 0 1 380px; }
  input, button { font: inherit; font-size: 14px; padding: 6px 10px; border: 1px solid var(--line); border-radius: 6px; background: var(--card); color: inherit; }
  input { flex: 1; min-width: 0; }
  button { color: var(--accent); cursor: pointer; }
  button:hover { border-color: var(--accent); }
  table { width: 100%; border-collapse: separate; border-spacing: 0; background: var(--card); border: 1px solid var(--line); border-radius: 8px; }
  th, td { padding: 7px 12px; text-align: left; vertical-align: top; font-size: 14px; font-variant-numeric: tabular-nums; }
  tr:not(:last-child) > * { border-bottom: 1px solid var(--line); }
  th { color: var(--dim); font-weight: 500; white-space: nowrap; }
  th:only-of-type { width: 170px; }
  .h { font-family: ui-monospace, monospace; font-size: 13px; word-break: break-all; }
  td .short { display: inline-block; max-width: 17ch; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; vertical-align: bottom; }
  section { overflow-x: auto; }
  p { color: var(--dim); }
  @media (max-width: 600px) { th, td { padding: 6px 8px; } th:only-of-type { width: auto; } }
";

fn page(title: &str, content: Html) -> Html {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) " - Dark Scruple" }
                style { (Html::from_already_escaped_const(CSS)) }
                script type="module" src="/datastar.js" {}
            }
            body {
                header {
                    h1 { a href="/" { "Dark Scruple" } }
                    form action="/search" {
                        input name="q" size="30" placeholder="height, block hash or txid" required;
                        button { "search" }
                    }
                }
                (content)
            }
        }
    }
}

pub fn message(message: &str) -> Html {
    page(message, html! { p { (message) } })
}

fn amount(amount: Amount) -> Html {
    html! { (amount) " " (TICKER) }
}

/// In the time zone of the browser
fn time(time: u32) -> Html {
    html! {
        time data-text={ "new Date(" (time) " * 1000).toLocaleString()" } { (time) }
    }
}

fn block_link(hash: BlockHash) -> Html {
    html! { a .h.short href={ "/block/" (hash) } title=(hash) { (hash) } }
}

fn tx_link(txid: Txid) -> Html {
    html! { a .h.short href={ "/tx/" (txid) } title=(txid) { (txid) } }
}

fn fee(transaction: &Transaction) -> Amount {
    transaction.get_fee().unwrap_or(Amount::ZERO)
}

fn coinbase_value(coinbase: &Coinbase) -> Amount {
    coinbase.value().unwrap_or(Amount::ZERO)
}

fn withdrawals<'a>(
    chain: &Chain,
    rows: impl IntoIterator<Item = (Txid, &'a Withdrawal)>,
) -> Html {
    html! {
        table {
            tr { th { "tx" } th { "amount" } th { "scruple address" } }
            @for (txid, withdrawal) in rows {
                tr {
                    td { (tx_link(txid)) }
                    td { (amount(withdrawal.payout)) }
                    td .h { (chain.main_chain().format_address(&withdrawal.receiver)) }
                }
            }
        }
    }
}

fn transactions(transactions: &[Transaction]) -> Html {
    html! {
        table {
            tr { th { "tx" } th { "kind" } th { "fee" } th { "size" } }
            @for transaction in transactions {
                tr {
                    td { (tx_link(transaction.txid())) }
                    td {
                        @match &transaction.withdrawal {
                            Some(withdrawal) => { "withdraws " (amount(withdrawal.payout)) }
                            None => "transfer",
                        }
                    }
                    td { (amount(fee(transaction))) }
                    td { (transaction.canonical_size().unwrap_or(0)) " B" }
                }
            }
        }
    }
}

/// Active blocks from the specified height downwards
fn block_list(
    chain: &Chain,
    rotxn: &RoTxn,
    from: u32,
) -> Result<Html, chain::Error> {
    let mut rows = Vec::new();
    for height in (0..=from).rev().take(PAGE_LEN as usize) {
        let Some(hash) = chain.state().try_get_block_hash(rotxn, height)?
        else {
            continue;
        };
        let header = chain.archive().get_header(rotxn, hash)?;
        let body = chain.archive().get_body(rotxn, hash)?;
        let deposits = chain
            .state()
            .try_get_block_effects(rotxn, hash)?
            .map_or(0, |effects| effects.deposits.len());
        rows.push(html! {
            tr {
                td { a href={ "/block/" (hash) } { (height) } }
                td { (block_link(hash)) }
                td { (time(header.time)) }
                td { (body.transactions.len()) }
                td { (deposits) }
                td { (amount(coinbase_value(&body.coinbase))) }
            }
        });
    }
    Ok(html! {
        table {
            tr { th { "height" } th { "hash" } th { "time" } th { "txs" } th { "deposits" } th { "fees" } }
            @for row in rows { (row) }
        }
        @if from >= PAGE_LEN {
            p { a href={ "/blocks?from=" (from - PAGE_LEN) } { "older blocks" } }
        }
    })
}

pub fn live(chain: &Chain) -> Result<Html, chain::Error> {
    let rotxn = chain.env().read_txn()?;
    let main_chain = chain.main_chain();
    let tip = chain.try_get_tip(&rotxn)?;
    let pool_value = chain.state().get_pool_value(&rotxn)?;
    let pending = chain.state().get_pending_withdrawals(&rotxn)?;
    let mempool = chain.mempool().take_all(&rotxn)?;
    let blocks = match &tip {
        Some(tip) => block_list(chain, &rotxn, tip.height)?,
        None => html! { p { "no blocks yet" } },
    };
    Ok(html! {
        main #live {
            table {
                tr { th { "network" } td { (main_chain.network()) ", drivechain slot " (main_chain.slot()) } }
                @if let Some(tip) = &tip {
                    tr { th { "height" } td { (tip.height) } }
                }
                tr { th { "total value" } td { (amount(pool_value)) } }
            }
            section {
                h2 { "blocks" }
                (blocks)
            }
            section {
                h2 { "mempool" }
                @if mempool.is_empty() { p { "empty" } } @else { (transactions(&mempool)) }
            }
            section {
                h2 { "pending withdrawals" }
                @if pending.is_empty() {
                    p { "none" }
                } @else {
                    (withdrawals(chain, pending.iter().map(|pending| (pending.txid, &pending.withdrawal))))
                }
            }
        }
    })
}

pub fn index(live: Html) -> Html {
    page(
        "blocks",
        html! {
            div data-init="@get('/updates', {retryMaxCount: 1000000})" {}
            (live)
        },
    )
}

pub fn blocks(chain: &Chain, from: u32) -> Result<Html, chain::Error> {
    let rotxn = chain.env().read_txn()?;
    let tip = chain.try_get_tip(&rotxn)?.map_or(0, |tip| tip.height);
    let list = block_list(chain, &rotxn, from.min(tip))?;
    Ok(page("blocks", html! { section { h2 { "blocks" } (list) } }))
}

pub fn block(
    chain: &Chain,
    hash: BlockHash,
) -> Result<Option<Html>, chain::Error> {
    let rotxn = chain.env().read_txn()?;
    let Some(header) = chain.archive().try_get_header(&rotxn, hash)? else {
        return Ok(None);
    };
    let Some(body) = chain.archive().try_get_body(&rotxn, hash)? else {
        return Ok(None);
    };
    let height = chain.archive().get_height(&rotxn, hash)?;
    let is_active = chain.try_get_active_height(&rotxn, hash)?.is_some();
    let next = match height.checked_add(1) {
        Some(next) if is_active => {
            chain.state().try_get_block_hash(&rotxn, next)?
        }
        _ => None,
    };
    let effects = chain
        .state()
        .try_get_block_effects(&rotxn, hash)?
        .unwrap_or_default();
    let Body {
        coinbase,
        transactions: txs,
    } = &body;
    let content = html! {
        h2 { "block " (height) }
        @if !is_active { p { "This block is not in the active chain." } }
        table {
            tr { th { "hash" } td .h { (hash) } }
            tr {
                th { "previous" }
                td { @match header.prev_side_hash { Some(hash) => (block_link(hash)), None => "none" } }
            }
            @if let Some(next) = next { tr { th { "next" } td { (block_link(next)) } } }
            tr { th { "time" } td { (time(header.time)) } }
            tr { th { "scruple block" } td .h { (header.main_ref.height) " " (header.main_ref.hash) } }
            tr { th { "merkle root" } td .h { (header.merkle_root) } }
            tr { th { "target" } td .h { (format!("{:08x}", header.bits)) } }
            tr { th { "fees" } td { (amount(coinbase_value(coinbase))) } }
            tr { th { "size" } td { (body.canonical_size().unwrap_or(0)) " B" } }
        }
        section {
            h3 { "transactions" }
            @if txs.is_empty() { p { "none" } } @else { (transactions(txs)) }
        }
        @if !effects.deposits.is_empty() {
            section {
                h3 { "deposits" }
                table {
                    tr { th { "deposit address" } th { "amount" } }
                    @for credited in &effects.deposits {
                        tr {
                            td .h { (credited.deposit.address) }
                            td { (amount(credited.deposit.value)) }
                        }
                    }
                }
            }
        }
        @if !effects.settled.is_empty() {
            section {
                h3 { "withdrawals paid by scruple" }
                (withdrawals(chain, effects.settled.iter().map(|settled| (settled.txid, &settled.withdrawal))))
            }
        }
    };
    Ok(Some(page(&format!("block {height}"), content)))
}

pub fn transaction(
    chain: &Chain,
    txid: Txid,
) -> Result<Option<Html>, chain::Error> {
    let rotxn = chain.env().read_txn()?;
    let inclusion = chain.state().try_get_tx_inclusion(&rotxn, txid)?;
    let transaction = match inclusion {
        Some((hash, index)) => chain
            .archive()
            .get_body(&rotxn, hash)?
            .transactions
            .into_iter()
            .nth(index as usize),
        None => chain.mempool().try_get(&rotxn, txid)?,
    };
    let Some(transaction) = transaction else {
        return Ok(None);
    };
    let content = html! {
        h2 { "transaction" }
        table {
            tr { th { "txid" } td .h { (txid) } }
            tr {
                th { "block" }
                td { @match inclusion { Some((hash, _)) => (block_link(hash)), None => "unconfirmed" } }
            }
            tr { th { "fee" } td { (amount(fee(&transaction))) } }
            tr { th { "size" } td { (transaction.canonical_size().unwrap_or(0)) " B" } }
            tr { th { "shielded actions" } td { (transaction.orchard_bundle.actions().len()) } }
            @if let Some(withdrawal) = &transaction.withdrawal {
                tr { th { "withdraws" } td { (amount(withdrawal.payout)) } }
                tr {
                    th { "to scruple address" }
                    td .h { (chain.main_chain().format_address(&withdrawal.receiver)) }
                }
            }
            @if !transaction.program.is_empty() {
                tr { th { "program" } td .h { (const_hex::encode(&transaction.program)) } }
                tr {
                    th { "payload" }
                    td .h { @for item in &transaction.payload { div { (const_hex::encode(item)) } } }
                }
            }
        }
        p { "Shielded amounts and addresses are private." }
    };
    Ok(Some(page("transaction", content)))
}
