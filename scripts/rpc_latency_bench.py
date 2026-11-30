#!/usr/bin/env python3
"""RPC latency benchmark for an XRPL server (quaxar or rippled).

Standard library only, so the same file runs on every host. The client runs on
the server's own host against 127.0.0.1, so network latency is not part of
the numbers; `ping` gives the per-request floor of client plus HTTP stack.

  generate  Build a request set from the server's own recent ledgers: pin a
            validated ledger L, discover a busy account, a recent transaction,
            an offer and books, and write every case to a JSON file. Use one
            file for every server measured together, so all of them answer the
            same requests about the same ledger.
  run       Send each case CALLS times in a row, for ROUNDS rounds, shuffling
            the case order every round. One keep-alive HTTP connection, one
            request at a time, a pause between requests. Writes one JSON line
            per request.

Safety (the server may be a live validator): before each case the client
checks server_info and waits, then aborts, if the server is not full/proposing
or its validated ledger is older than --max-age seconds. Touch
/tmp/rpc_bench.stop to stop after the current request.

  rpc_latency_bench.py generate --out cases.json
  rpc_latency_bench.py run --cases cases.json --server quaxar --out samples.jsonl
  rpc_latency_bench.py capture --cases cases.json --out responses.jsonl
"""
import argparse
import collections
import hashlib
import http.client
import json
import os
import random
import socket
import sys
import time

STOP_FILE = "/tmp/rpc_bench.stop"
BITSTAMP = "rvYAfWj5gh67oV6fW32ZzP3Aw4Eubs59B"
RLUSD_ISSUER = "rMxCKbEDwqr76QuheSUMdEGf4B9xJ8m5De"
RLUSD = "524C555344000000000000000000000000000000"
GENESIS = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh"
# Result members that differ between calls or servers without meaning
# anything for this comparison (not part of the result digest).
VOLATILE = {"ledger_current_index", "warnings", "warning", "status", "validated"}


XRPL_ALPHABET = "rpshnaf39wBUDNEGHJKLM4PQRST7VWXYZ2bcdeCg65jkm8oFqi1tuvAxyz"


def classic_address(account_id):
    """Encode 20 bytes as a classic r-address (base58check, XRPL alphabet)."""
    payload = b"\x00" + account_id
    check = hashlib.sha256(hashlib.sha256(payload).digest()).digest()[:4]
    number = int.from_bytes(payload + check, "big")
    text = ""
    while number:
        number, rem = divmod(number, 58)
        text = XRPL_ALPHABET[rem] + text
    return "r" * (len(payload + check) - len((payload + check).lstrip(b"\x00"))) + text


# A well-formed account that cannot exist: fixed bytes, so every run and both
# servers ask for the same one.
NO_SUCH_ACCOUNT = classic_address(hashlib.sha256(b"quaxar rpc bench: no such account").digest()[:20])


class Client:
    def __init__(self, host, port, timeout):
        self.host, self.port, self.timeout = host, port, timeout
        self.conn = None

    def _connect(self):
        self.conn = http.client.HTTPConnection(self.host, self.port, timeout=self.timeout)
        self.conn.connect()
        self.conn.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)

    def call(self, method, params):
        """Return (latency_ns, body_bytes, parsed_json_or_None, error_text)."""
        body = json.dumps({"method": method, "params": [params]})
        headers = {"Content-Type": "application/json"}
        for attempt in (0, 1):
            if self.conn is None:
                self._connect()
            try:
                start = time.perf_counter_ns()
                self.conn.request("POST", "/", body, headers)
                response = self.conn.getresponse()
                raw = response.read()
                elapsed = time.perf_counter_ns() - start
                break
            except (http.client.HTTPException, OSError) as error:
                self.conn = None
                if attempt:
                    return None, 0, None, f"transport: {error}"
        try:
            parsed = json.loads(raw)
        except ValueError:
            return elapsed, len(raw), None, "invalid json"
        result = parsed.get("result", {}) if isinstance(parsed, dict) else {}
        error = result.get("error") or (None if result.get("status") == "success" else "status")
        return elapsed, len(raw), result, error


def rpc(client, method, **params):
    _, _, result, error = client.call(method, params)
    if error:
        raise RuntimeError(f"{method}: {error} {json.dumps(result)[:300]}")
    return result


# --- generate ---------------------------------------------------------------


def generate(args):
    client = Client(args.host, args.port, 120)
    info = rpc(client, "server_info")["info"]
    validated = info["validated_ledger"]["seq"]
    pinned = validated - args.back
    print(f"server {info.get('build_version')} state {info['server_state']} "
          f"validated {validated} complete {info.get('complete_ledgers')} pin {pinned}",
          file=sys.stderr)

    # Recent transactions: who is busy, who trades, one transaction to look up.
    senders, traders, minters, hashes = collections.Counter(), collections.Counter(), collections.Counter(), []
    books, pools, nft_ids = collections.Counter(), collections.Counter(), []
    ledger_hash = None
    for seq in range(pinned, pinned - args.scan, -1):
        ledger = rpc(client, "ledger", ledger_index=seq, transactions=True, expand=True)["ledger"]
        if seq == pinned:
            ledger_hash = ledger.get("ledger_hash") or ledger.get("hash")
        for change in rpc(client, "book_changes", ledger_index=seq).get("changes", []):
            books[(change["currency_a"], change["currency_b"])] += 1
        for entry in ledger.get("transactions", []):
            # API v1 puts the fields at the top level, v2 under tx_json.
            tx = entry.get("tx_json", entry) if isinstance(entry, dict) else {}
            account = tx.get("Account")
            if not account:
                continue
            senders[account] += 1
            if tx.get("TransactionType") == "OfferCreate":
                traders[account] += 1
            if tx.get("TransactionType") == "NFTokenMint":
                minters[account] += 1
            if tx.get("TransactionType") == "NFTokenCreateOffer" and tx.get("NFTokenID") and len(nft_ids) < 3:
                nft_ids.append(tx["NFTokenID"])
            if str(tx.get("TransactionType", "")).startswith("AMM") and "Asset" in tx and "Asset2" in tx:
                pools[json.dumps([tx["Asset"], tx["Asset2"]], sort_keys=True)] += 1
            tx_id = entry.get("hash") or tx.get("hash")
            if tx.get("TransactionType") == "Payment" and tx_id and len(hashes) < 5:
                hashes.append(tx_id)
    # A sender can delete its account (AccountDelete) inside the scanned
    # ledgers; only accounts that exist at the pinned ledger are usable.
    def exists(account):
        return client.call("account_info", {"account": account, "ledger_index": pinned})[3] is None

    live = [a for a, _ in senders.most_common(20) if exists(a)]
    busy = live[0]
    trader = next((a for a, _ in traders.most_common(10) if exists(a)), busy)
    # A recent sender that is not `busy`, as a payment destination that needs
    # no destination tag in practice.
    receiver = next((a for a in live if a != busy), GENESIS)
    tx_hash = hashes[0] if hashes else None
    first = pinned - args.scan + 1
    L = pinned
    usd = {"currency": "USD", "issuer": BITSTAMP}
    rlusd = {"currency": RLUSD, "issuer": RLUSD_ISSUER}
    offer = rpc(client, "book_offers", taker_pays={"currency": "XRP"}, taker_gets=usd,
                limit=1, ledger_index=L).get("offers", [{}])
    offer_index = offer[0].get("index") if offer else None

    # name, tier, method, params. Tiers: trivial, point, medium, heavy.
    cases = [
        ("ping", "trivial", "ping", {}),
        ("server_info", "trivial", "server_info", {}, {"compare": "keys"}),
        ("server_state", "trivial", "server_state", {}, {"compare": "keys"}),
        ("fee", "trivial", "fee", {}, {"compare": "keys"}),
        ("ledger_current", "trivial", "ledger_current", {}, {"compare": "keys"}),
        ("ledger_closed", "trivial", "ledger_closed", {}, {"compare": "keys"}),
        ("account_info_small", "point", "account_info", {"account": GENESIS, "ledger_index": L}),
        ("account_info_issuer", "point", "account_info", {"account": BITSTAMP, "ledger_index": L}),
        ("account_info_busy", "point", "account_info", {"account": busy, "ledger_index": L}),
        ("ledger_entry_account", "point", "ledger_entry", {"account_root": busy, "ledger_index": L}),
        ("ledger_header", "point", "ledger", {"ledger_index": L}),
        ("deposit_authorized", "point", "deposit_authorized",
         {"source_account": busy, "destination_account": BITSTAMP, "ledger_index": L}),
        ("account_currencies_issuer", "point", "account_currencies", {"account": BITSTAMP, "ledger_index": L}),
        ("amm_info_xrp_rlusd", "point", "amm_info", {"asset": {"currency": "XRP"}, "asset2": rlusd, "ledger_index": L}),
        ("account_lines_200", "medium", "account_lines", {"account": BITSTAMP, "limit": 200, "ledger_index": L}),
        ("account_objects_200", "medium", "account_objects", {"account": BITSTAMP, "limit": 200, "ledger_index": L}),
        ("account_offers_trader", "medium", "account_offers", {"account": trader, "limit": 200, "ledger_index": L}),
        ("book_offers_usd_50", "medium", "book_offers",
         {"taker_pays": {"currency": "XRP"}, "taker_gets": usd, "limit": 50, "ledger_index": L}),
        ("book_offers_rlusd_200", "medium", "book_offers",
         {"taker_pays": {"currency": "XRP"}, "taker_gets": rlusd, "limit": 200, "ledger_index": L}),
        ("ledger_tx_hashes", "medium", "ledger", {"ledger_index": L, "transactions": True}),
        ("book_changes", "medium", "book_changes", {"ledger_index": L}),
        ("noripple_check_50", "medium", "noripple_check",
         {"account": BITSTAMP, "role": "gateway", "limit": 50, "ledger_index": L}),
        ("account_tx_busy_50", "medium", "account_tx",
         {"account": busy, "ledger_index_min": first, "ledger_index_max": L, "limit": 50}),
        ("ledger_full_expanded", "heavy", "ledger", {"ledger_index": L, "transactions": True, "expand": True}),
        ("ledger_data_256", "heavy", "ledger_data", {"ledger_index": L, "limit": 256}),
        ("ledger_data_2048_binary", "heavy", "ledger_data", {"ledger_index": L, "limit": 2048, "binary": True}),
        ("account_tx_busy_200", "heavy", "account_tx",
         {"account": busy, "ledger_index_min": first, "ledger_index_max": L, "limit": 200}),
        ("account_lines_400", "heavy", "account_lines", {"account": BITSTAMP, "limit": 400, "ledger_index": L}),
        ("ripple_path_find_rlusd", "heavy", "ripple_path_find",
         {"source_account": busy, "destination_account": RLUSD_ISSUER,
          "destination_amount": dict(rlusd, value="1"), "ledger_index": L}),
    ]
    if tx_hash:
        cases.insert(11, ("tx_recent", "point", "tx", {"transaction": tx_hash}))
    if offer_index:
        cases.insert(11, ("ledger_entry_offer", "point", "ledger_entry", {"index": offer_index, "ledger_index": L}))
    if minters:
        cases.insert(len(cases) - 6, ("account_nfts_minter", "medium", "account_nfts",
                                      {"account": minters.most_common(1)[0][0], "limit": 100, "ledger_index": L}))

    # DEX and AMM. Reads are pinned to L. `simulate` runs a transaction against
    # the open ledger without signing or submitting it, so it measures trade
    # execution (offer crossing, AMM math) with no effect on the network; its
    # result depends on the open ledger, so it is not compared across servers.
    def asset(text):
        if text == "XRP_drops":
            return {"currency": "XRP"}
        issuer, currency = text.split("/", 1)
        return {"currency": currency, "issuer": issuer}

    for rank, ((a, b), _) in enumerate(books.most_common(3)):
        cases.append((f"dex_book_offers_top{rank + 1}", "dex", "book_offers",
                      {"taker_pays": asset(a), "taker_gets": asset(b), "limit": 20, "ledger_index": L}))
        cases.append((f"dex_amm_info_top{rank + 1}", "dex", "amm_info",
                      {"asset": asset(a), "asset2": asset(b), "ledger_index": L}))
    for rank, (pair, _) in enumerate(pools.most_common(3)):
        first_asset, second_asset = json.loads(pair)
        normal = lambda x: {"currency": "XRP"} if x.get("currency") == "XRP" else x
        cases.append((f"dex_amm_info_active{rank + 1}", "dex", "amm_info",
                      {"asset": normal(first_asset), "asset2": normal(second_asset), "ledger_index": L}))
    cases += [
        ("dex_simulate_payment_xrp", "dex", "simulate",
         {"tx_json": {"TransactionType": "Payment", "Account": busy, "Destination": receiver, "Amount": "1000000"}},
         {"compare": "keys"}),
        ("dex_simulate_offer_cross_rlusd", "dex", "simulate",
         {"tx_json": {"TransactionType": "OfferCreate", "Account": busy, "TakerGets": "1000000",
                      "TakerPays": dict(rlusd, value="0.5")}}, {"compare": "keys"}),
        ("dex_simulate_amm_deposit_xrp", "dex", "simulate",
         {"tx_json": {"TransactionType": "AMMDeposit", "Account": busy, "Asset": {"currency": "XRP"},
                      "Asset2": rlusd, "Amount": "1000000", "Flags": 0x00080000}}, {"compare": "keys"}),
    ]
    # A failed simulate (tec) is still a full execution; only RPC errors drop.
    if tx_hash:
        cases += [
            ("tx_recent_v2", "variant", "tx", {"transaction": tx_hash, "api_version": 2}),
            ("tx_recent_binary", "variant", "tx", {"transaction": tx_hash, "binary": True}),
            ("transaction_entry", "point", "transaction_entry", {"tx_hash": tx_hash, "ledger_index": L}),
        ]
    if ledger_hash:
        cases.append(("ledger_by_hash", "variant", "ledger", {"ledger_hash": ledger_hash}))
    cases += coverage_cases(client, L, first, busy, trader, senders, nft_ids, validated)

    # Cases the server cannot answer are kept, marked, and skipped by the
    # latency run (they would only time an error path). The response capture
    # still sends them: an error on one server only is a parity finding.
    # Cases built with expect_error are error-path checks and always run.
    kept, dropped = [], []
    for case in cases:
        name, tier, method, params = case[:4]
        extra = case[4] if len(case) > 4 else {}
        if extra.get("page_of"):
            kept.append((name, tier, method, params, None, extra))
            continue
        _, _, result, error = client.call(method, params)
        if extra.get("expect_error"):
            error = None if error else "expected an error, got success"
        (dropped if error else kept).append((name, tier, method, params, error, extra))
    for name, _, method, _, error, _ in dropped:
        print(f"unanswered {name} ({method}): {error}", file=sys.stderr)
    out = {
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "generated_on": info.get("build_version"),
        "pinned_ledger": L,
        "history_window": [first, L],
        "accounts": {"busy": busy, "trader": trader, "issuer": BITSTAMP, "small": GENESIS},
        "cases": [dict({"name": n, "tier": t, "method": m, "params": p}, **x) for n, t, m, p, _, x in kept]
        + [dict({"name": n, "tier": t, "method": m, "params": p, "gen_error": e}, **x)
           for n, t, m, p, e, x in dropped],
    }
    with open(args.out, "w") as handle:
        json.dump(out, handle, indent=1)
    print(f"wrote {len(kept)} answered and {len(dropped)} unanswered cases to {args.out}", file=sys.stderr)


def coverage_cases(client, L, first, busy, trader, senders, nft_ids, validated):
    """Every other public method, object types, API v2, binary, pagination,
    admin reads and error paths. Each entry: (name, tier, method, params[, extra])
    where extra may set expect_error, compare ("exact" | "keys" | "none") and
    page_of (time page 2, using the marker each server returns for that case)."""
    keys, none = {"compare": "keys"}, {"compare": "none"}
    rlusd = {"currency": RLUSD, "issuer": RLUSD_ISSUER}
    usd = {"currency": "USD", "issuer": BITSTAMP}
    out = [
        ("version", "meta", "version", {}),
        ("server_definitions", "meta", "server_definitions", {}),
        ("feature_all", "meta", "feature", {}),
        ("feature_amm", "meta", "feature", {"feature": "AMM"}),
        ("random", "meta", "random", {}, none),
        ("manifest_quaxar", "meta", "manifest", {"public_key": "n9K4MSvBALQDBWbfJDzrssXi1FTxxYdkpJDgjV91R7FyEBaAa6Rw"}),
        ("server_info_counters", "meta", "server_info", {"counters": True}, keys),
        ("validators", "admin", "validators", {}, keys),
        ("validator_list_sites", "admin", "validator_list_sites", {}, keys),
        ("unl_list", "admin", "unl_list", {}, keys),
        ("consensus_info", "admin", "consensus_info", {}, keys),
        ("peers", "admin", "peers", {}, keys),
        ("fetch_info", "admin", "fetch_info", {}, keys),
        ("ledger_header_method", "point", "ledger_header", {"ledger_index": L}),
        ("owner_info", "medium", "owner_info", {"account": busy, "ledger_index": L}),
        ("tx_history", "medium", "tx_history", {"start": 0}, keys),
        ("account_info_v2", "variant", "account_info", {"account": busy, "ledger_index": L, "api_version": 2}),
        ("account_info_signer_lists", "variant", "account_info", {"account": busy, "ledger_index": L, "signer_lists": True}),
        ("account_lines_peer", "variant", "account_lines", {"account": BITSTAMP, "peer": busy, "ledger_index": L}),
        ("account_objects_type_offer", "variant", "account_objects", {"account": trader, "type": "offer", "limit": 50, "ledger_index": L}),
        ("account_objects_type_state", "variant", "account_objects", {"account": BITSTAMP, "type": "state", "limit": 50, "ledger_index": L}),
        ("account_tx_v2", "variant", "account_tx", {"account": busy, "ledger_index_min": first, "ledger_index_max": L, "limit": 50, "api_version": 2}),
        ("account_tx_binary", "variant", "account_tx", {"account": busy, "ledger_index_min": first, "ledger_index_max": L, "limit": 50, "binary": True}),
        ("account_tx_forward", "variant", "account_tx", {"account": busy, "ledger_index_min": first, "ledger_index_max": L, "limit": 50, "forward": True}),
        ("account_tx_one_ledger", "variant", "account_tx", {"account": busy, "ledger_index": L}),
        ("ledger_expanded_v2", "variant", "ledger", {"ledger_index": L, "transactions": True, "expand": True, "api_version": 2}),
        ("ledger_tx_binary", "variant", "ledger", {"ledger_index": L, "transactions": True, "expand": True, "binary": True}),
        ("ledger_owner_funds", "variant", "ledger", {"ledger_index": L, "transactions": True, "expand": True, "owner_funds": True}),
        ("ledger_data_v2", "variant", "ledger_data", {"ledger_index": L, "limit": 256, "api_version": 2}),
        ("ledger_data_type_amm", "variant", "ledger_data", {"ledger_index": L, "limit": 20, "type": "amm"}),
        ("book_offers_taker", "variant", "book_offers", {"taker_pays": {"currency": "XRP"}, "taker_gets": rlusd, "limit": 50, "taker": busy, "ledger_index": L}),
        ("book_offers_reverse", "variant", "book_offers", {"taker_pays": rlusd, "taker_gets": {"currency": "XRP"}, "limit": 50, "ledger_index": L}),
        ("book_offers_iou_iou", "variant", "book_offers", {"taker_pays": usd, "taker_gets": rlusd, "limit": 50, "ledger_index": L}),
        ("gateway_balances_rlusd", "heavy", "gateway_balances", {"account": RLUSD_ISSUER, "ledger_index": L}),
        ("ripple_path_find_validator", "dex", "ripple_path_find",
         {"source_account": busy, "destination_account": RLUSD_ISSUER, "destination_amount": dict(rlusd, value="1"), "ledger_index": L}),
        # Second pages: the marker comes from each server's own page 1.
        ("account_lines_200_page2", "page", "account_lines", {}, {"page_of": "account_lines_200"}),
        ("account_objects_200_page2", "page", "account_objects", {}, {"page_of": "account_objects_200"}),
        ("account_tx_busy_50_page2", "page", "account_tx", {}, {"page_of": "account_tx_busy_50"}),
        ("ledger_data_256_page2", "page", "ledger_data", {}, {"page_of": "ledger_data_256"}),
        # Error paths: the same error, code and message are expected.
        ("err_unknown_method", "error", "no_such_method", {}, {"expect_error": True}),
        ("err_account_malformed", "error", "account_info", {"account": "rNotAnAccount", "ledger_index": L}, {"expect_error": True}),
        ("err_account_not_found", "error", "account_info", {"account": NO_SUCH_ACCOUNT, "ledger_index": L}, {"expect_error": True}),
        ("err_account_missing", "error", "account_info", {"ledger_index": L}, {"expect_error": True}),
        ("err_ledger_future", "error", "ledger", {"ledger_index": validated + 100000}, {"expect_error": True}),
        ("err_ledger_pruned", "error", "ledger", {"ledger_index": L - 5000}, {"expect_error": True}),
        ("err_ledger_bad_index", "error", "ledger", {"ledger_index": "notaledger"}, {"expect_error": True}),
        ("err_tx_not_found", "error", "tx", {"transaction": "00" * 32}, {"expect_error": True}),
        ("err_tx_malformed", "error", "tx", {"transaction": "ABCD"}, {"expect_error": True}),
        ("err_ledger_entry_not_found", "error", "ledger_entry", {"index": "00" * 32, "ledger_index": L}, {"expect_error": True}),
        ("err_ledger_entry_no_selector", "error", "ledger_entry", {"ledger_index": L}, {"expect_error": True}),
        ("err_book_offers_no_gets", "error", "book_offers", {"taker_pays": {"currency": "XRP"}, "ledger_index": L}, {"expect_error": True}),
        ("err_account_lines_bad_marker", "error", "account_lines", {"account": BITSTAMP, "marker": "garbage", "ledger_index": L}, {"expect_error": True}),
        ("err_account_tx_bad_range", "error", "account_tx", {"account": busy, "ledger_index_min": L, "ledger_index_max": first}, {"expect_error": True}),
        ("err_amm_not_found", "error", "amm_info", {"asset": {"currency": "XRP"}, "asset2": {"currency": "ZZZ", "issuer": BITSTAMP}, "ledger_index": L}, {"expect_error": True}),
        ("err_bad_api_version", "error", "account_info", {"account": busy, "ledger_index": L, "api_version": 99}, {"expect_error": True}),
    ]

    # One example of every ledger object type found among recent senders and
    # the two issuers, looked up by index (JSON and binary) and by type.
    found = {}
    for account in [BITSTAMP, RLUSD_ISSUER] + [a for a, _ in senders.most_common(40)]:
        objects = rpc(client, "account_objects", account=account, limit=400, ledger_index=L).get("account_objects", [])
        for obj in objects:
            found.setdefault(obj.get("LedgerEntryType"), (account, obj))
    for entry_type, (owner, obj) in sorted(found.items()):
        key = entry_type.lower()
        out.append((f"ledger_entry_{key}", "point", "ledger_entry", {"index": obj["index"], "ledger_index": L}))
        out.append((f"ledger_entry_{key}_binary", "variant", "ledger_entry",
                    {"index": obj["index"], "ledger_index": L, "binary": True}))
        typed = None
        if entry_type == "Offer":
            typed = {"offer": {"account": obj["Account"], "seq": obj["Sequence"]}}
        elif entry_type == "RippleState":
            typed = {"ripple_state": {"accounts": [obj["LowLimit"]["issuer"], obj["HighLimit"]["issuer"]],
                                      "currency": obj["Balance"]["currency"]}}
        elif entry_type == "Ticket":
            typed = {"ticket": {"account": obj["Account"], "ticket_seq": obj["TicketSequence"]}}
        elif entry_type == "Escrow":
            typed = {"escrow": {"owner": obj["Account"], "seq": obj.get("Sequence", 0)}} if "Sequence" in obj else None
        elif entry_type == "Oracle":
            typed = {"oracle": {"account": obj["Owner"], "oracle_document_id": obj["OracleDocumentID"]}}
            out.append(("get_aggregate_price", "dex", "get_aggregate_price",
                        {"oracles": [{"account": obj["Owner"], "oracle_document_id": obj["OracleDocumentID"]}],
                         "base_asset": obj["PriceDataSeries"][0]["PriceData"]["BaseAsset"],
                         "quote_asset": obj["PriceDataSeries"][0]["PriceData"]["QuoteAsset"],
                         "ledger_index": L}))
        elif entry_type == "PayChannel":
            out.append(("account_channels", "medium", "account_channels",
                        {"account": obj["Account"], "ledger_index": L}))
        elif entry_type == "Vault":
            out.append(("vault_info", "point", "vault_info", {"vault_id": obj["index"], "ledger_index": L}))
        if typed:
            out.append((f"ledger_entry_{key}_typed", "variant", "ledger_entry", dict(typed, ledger_index=L)))
    out.append(("ledger_entry_directory_owner", "variant", "ledger_entry", {"directory": {"owner": busy}, "ledger_index": L}))
    out.append(("ledger_entry_amm_typed", "variant", "ledger_entry",
                {"amm": {"asset": {"currency": "XRP"}, "asset2": rlusd}, "ledger_index": L}))
    for rank, nft in enumerate(nft_ids[:1]):
        out.append(("nft_sell_offers", "medium", "nft_sell_offers", {"nft_id": nft, "ledger_index": L}))
        out.append(("nft_buy_offers", "medium", "nft_buy_offers", {"nft_id": nft, "ledger_index": L}))
    return out


# --- run --------------------------------------------------------------------


def digest(result):
    if not isinstance(result, dict):
        return None
    clean = {k: v for k, v in result.items() if k not in VOLATILE}
    return hashlib.sha256(json.dumps(clean, sort_keys=True).encode()).hexdigest()[:16]


def healthy(client, max_age):
    for _ in range(12):
        if os.path.exists(STOP_FILE):
            return False, "stop file"
        try:
            info = rpc(client, "server_info")["info"]
            state = info.get("server_state")
            age = info.get("validated_ledger", {}).get("age", 999)
            if state in ("full", "proposing", "validating") and age <= max_age:
                return True, f"{state} age={age}"
            note = f"{state} age={age}"
        except RuntimeError as error:
            note = str(error)
        time.sleep(5)
    return False, note


def resolve(client, case, by_name):
    """Return (method, params) to send. A page_of case asks this server for
    page 1 of the named case and sends page 2 with the marker it returned."""
    if not case.get("page_of"):
        return case["method"], case["params"]
    base = by_name[case["page_of"]]
    _, _, result, error = client.call(base["method"], base["params"])
    marker = (result or {}).get("marker")
    if error or marker is None:
        return None, f"page 1 gave no marker ({error})"
    return base["method"], dict(base["params"], marker=marker)


def capture(args):
    """Send every case once and keep each full response, for the response diff."""
    spec = json.load(open(args.cases))
    by_name = {c["name"]: c for c in spec["cases"]}
    client = Client(args.host, args.port, args.timeout)
    with open(args.out, "w") as out:
        for case in spec["cases"]:
            method, params = resolve(client, case, by_name)
            if method is None:
                out.write(json.dumps({"name": case["name"], "transport_error": params}) + "\n")
                continue
            body = json.dumps({"method": method, "params": [params]}).encode()
            raw = None
            try:
                client.conn = client.conn or None
                if client.conn is None:
                    client._connect()
                client.conn.request("POST", "/", body, {"Content-Type": "application/json"})
                response = client.conn.getresponse()
                raw = response.read()
                status = response.status
                parsed = json.loads(raw)
            except Exception as error:  # keep going: a broken case is a finding
                client.conn = None
                out.write(json.dumps({"name": case["name"], "transport_error": str(error),
                                      "raw": raw.decode(errors="replace")[:2000] if raw else None}) + "\n")
                continue
            out.write(json.dumps({"name": case["name"], "http_status": status, "response": parsed}) + "\n")
            time.sleep(args.pause_ms / 1000)
    print(f"captured {len(spec['cases'])} cases to {args.out}", file=sys.stderr)
    return 0


def run(args):
    spec = json.load(open(args.cases))
    by_name = {c["name"]: c for c in spec["cases"]}
    # Unanswered cases (gen_error) would only time an error path; skip them.
    cases = [c for c in spec["cases"] if not c.get("gen_error")
             and (not args.only or c["name"] in args.only.split(","))]
    client = Client(args.host, args.port, args.timeout)
    out = open(args.out, "a")
    meta = rpc(client, "server_info")["info"]
    out.write(json.dumps({"kind": "meta", "server": args.server, "label": args.label,
                          "host": socket.gethostname(), "build": meta.get("build_version"),
                          "pinned_ledger": spec["pinned_ledger"], "rounds": args.rounds,
                          "calls": args.calls, "pause_ms": args.pause_ms,
                          "started": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}) + "\n")
    for round_no in range(args.rounds):
        order = cases[:]
        random.Random(1000 + round_no).shuffle(order)
        for case in order:
            ok, note = healthy(client, args.max_age)
            if not ok:
                out.write(json.dumps({"kind": "abort", "round": round_no, "case": case["name"], "why": note}) + "\n")
                print(f"aborting: {note}", file=sys.stderr)
                return 2
            pause = args.pause_ms * (4 if case["tier"] == "heavy" else 1) / 1000
            method, params = resolve(client, case, by_name)
            if method is None:
                out.write(json.dumps({"kind": "skip", "round": round_no, "case": case["name"], "why": params}) + "\n")
                continue
            for i in range(args.calls):
                elapsed, size, result, error = client.call(method, params)
                if case.get("expect_error"):
                    # An error is the expected answer; success is the failure.
                    error = None if error else "expected an error"
                out.write(json.dumps({
                    "kind": "sample", "server": args.server, "label": args.label, "round": round_no,
                    "case": case["name"], "tier": case["tier"], "method": case["method"], "i": i,
                    "lat_us": None if elapsed is None else round(elapsed / 1000, 1),
                    "bytes": size, "ok": error is None, "error": error,
                    "digest": digest(result) if i == 0 and case["method"] != "simulate" else None,
                    "engine": result.get("engine_result") if isinstance(result, dict) else None,
                    "t": round(time.time(), 3)}) + "\n")
                if os.path.exists(STOP_FILE):
                    print("stop file found", file=sys.stderr)
                    return 3
                time.sleep(pause)
            out.flush()
        print(f"round {round_no + 1}/{args.rounds} done", file=sys.stderr)
    out.write(json.dumps({"kind": "done", "finished": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}) + "\n")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=5005)
    sub = parser.add_subparsers(dest="cmd", required=True)
    gen = sub.add_parser("generate")
    gen.add_argument("--out", required=True)
    gen.add_argument("--back", type=int, default=10, help="pin this many ledgers below validated")
    gen.add_argument("--scan", type=int, default=20, help="recent ledgers scanned for accounts")
    r = sub.add_parser("run")
    r.add_argument("--cases", required=True)
    r.add_argument("--server", required=True, help="quaxar or rippled")
    r.add_argument("--label", default="", help="free text, for example the host profile")
    r.add_argument("--out", required=True)
    r.add_argument("--rounds", type=int, default=4)
    r.add_argument("--calls", type=int, default=15)
    r.add_argument("--pause-ms", type=int, default=50, help="between requests; x4 for heavy cases")
    r.add_argument("--max-age", type=int, default=15, help="max validated ledger age in seconds")
    r.add_argument("--timeout", type=float, default=60)
    r.add_argument("--only", default="", help="comma-separated case names")
    c = sub.add_parser("capture")
    c.add_argument("--cases", required=True)
    c.add_argument("--out", required=True)
    c.add_argument("--pause-ms", type=int, default=50)
    c.add_argument("--timeout", type=float, default=60)
    args = parser.parse_args()
    if args.cmd == "generate":
        generate(args)
        return 0
    if args.cmd == "capture":
        return capture(args)
    return run(args)


if __name__ == "__main__":
    sys.exit(main())
