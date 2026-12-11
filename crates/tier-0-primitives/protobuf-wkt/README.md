# protobuf-wkt

The `google.protobuf` well-known types (`Timestamp`, `Duration`, `Any`,
the wrappers, `Struct`/`Value`, …) as prost messages with serde
implementations of the protobuf JSON mapping. The generated protobuf crates
map `.google.protobuf` here (`cargo xtask gen-proto`), and hand-written code
uses `protobuf_wkt::Timestamp` and `protobuf_wkt::Duration`.

This is [`pbjson-types`](https://github.com/influxdata/pbjson) 0.7.0 (MIT,
see `LICENSE-MIT-pbjson`) brought in-house to drop its Chrono dependency
(RUSTSEC-2026-0543, unmaintained; pbjson-types 0.9 still uses Chrono):

- `src/gen/` is pbjson-types' build-script output, committed unchanged.
- `duration`, `list_value`, `null_value`, `struct`, `value` and `wrappers`
  are copied unchanged.
- `timestamp` ports the two Chrono functions pbjson-types called,
  `DateTime::<Utc>::to_rfc3339` and `DateTime::parse_from_rfc3339`, with
  Chrono's date range, leap-second handling, check order and error
  messages. The conversions to and from `chrono::DateTime` are dropped;
  nothing in the workspace used them.

Depends on: `prost` 0.13, `pbjson` 0.7, `serde`, `bytes`.

## Conformance

`tests/timestamp_vectors.rs` holds serialize and parse vectors recorded from
pbjson-types 0.7.0 with Chrono 0.4.45, including leap seconds, the
`-262143` and `+262142` year limits, offsets of 24 hours or more, and every
parse error. Before the switch, the two implementations were also compared
on about six million generated and mutated inputs, with identical results.
