# Canonical OfferCreate 3E8EFC65 fixture

Public XRPL JSON-RPC evidence for canonical transaction
`3E8EFC654307CE6940C803A1CD22858258A749EDFCA36C95D73FA72BDC730D0B` in validated
ledger `106132761` (transaction index `73`). It was downloaded from
`https://s1.ripple.com:51234/` at the time recorded in `manifest.json`.

## Canonical outcome

The transaction is an `OfferCreate` from `rw7nJtEN2YuLt57AfAKdfyFMMLHhTMJKdu`
that offers BRRL `255395` for RLUSD `50000`. The BRRL issuer has
`TickSize=5`. Canonical metadata reports `tesSUCCESS`, creates offer
`3441193612157BB5AAB7675DBE11B61EB73E0014ED7BD34F562565644E135C02`, and rounds
`TakerGets` to BRRL `255388.7016038411` at quality `5406f49bd58a9000`.

The fixture also keeps the parent ledger, the creator and issuer account
roots, both creator trust lines, and both book directions. They show that the
creator had BRRL funds and could accept RLUSD, that neither asset was globally
frozen, and that the reverse-book offer was worse than this placement, so the
offer was placed rather than filled by crossing.

## Root cause and source authority

Quaxar recorded `preflight=tesSUCCESS preclaim=tesSUCCESS apply=tefEXCEPTION`.
The bug was in OfferCreate tick-size application. Its local
`quality_to_rate_amount` built the fractional arithmetic rate with
`Issue::default()`, which is the native XRP issue. Native canonicalization
discarded the fractional IOU/IOU rate, and the buy-side division failed.

The upstream authority is `rippled/src/libxrpl/tx/transactors/dex/OfferCreate.cpp`,
`OfferCreate::applyGuts`, lines 679-703 in the rippled checkout used when the
fixture was captured. It computes
`Quality{saTakerGets, saTakerPays}.round(uTickSize).rate()` and passes that
no-issue arithmetic rate to `divide`. Quaxar's `quality_to_rate_amount` now
delegates to `protocol::amount_from_quality`, which builds both zero and
nonzero rates with `protocol::no_issue()`. The regression test
`canonical_3e8efc65_tick_size_offer_places_rounded_residual` in
`xrpld/app/tests/integration/offer_crossing.rs` checks the exact rounded
result and the successful offer placement.
