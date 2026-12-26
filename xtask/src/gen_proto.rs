//! `cargo xtask gen-proto` — regenerate committed prost bindings from the
//! vendored `.proto` sources under `proto/`.
//!
//! Uses `protox` (a pure-Rust protobuf compiler) so no `protoc` binary is
//! required. Generated files are committed; regenerate only after bumping
//! the vendored proto sources.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// One generation target: a set of proto roots compiled into one crate.
struct Target {
    /// Directories searched for imports (relative to repo root).
    includes: &'static [&'static str],
    /// Directories whose `.proto` files are compiled (relative to repo root).
    sources: &'static [&'static str],
    /// Output directory for generated Rust (relative to repo root).
    out: &'static str,
    /// `(proto path, rust path)` pairs resolved to other crates.
    extern_paths: &'static [(&'static str, &'static str)],
    /// Emit `registry.rs` mapping `Any` type URLs to JSON (de)serializers.
    any_registry: bool,
}

const TARGETS: &[Target] = &[
    Target {
        includes: &["proto/celestia-core", "proto/third_party"],
        sources: &["proto/celestia-core"],
        out: "crates/tier-1-protocol-types/celestia-core-proto/src/gen",
        extern_paths: &[(".google.protobuf", "::protobuf_wkt")],
        any_registry: false,
    },
    Target {
        includes: &[
            "proto/cosmos-sdk",
            "proto/ibc-go",
            "proto/celestia-app",
            "proto/hyperlane-cosmos",
            "proto/packet-forward-middleware",
            "proto/celestia-core",
            "proto/third_party",
        ],
        sources: &[
            "proto/cosmos-sdk",
            "proto/ibc-go",
            "proto/celestia-app",
            "proto/hyperlane-cosmos",
            "proto/packet-forward-middleware",
        ],
        out: "crates/tier-1-protocol-types/celestia-proto/src/gen",
        extern_paths: &[
            (".tendermint", "::celestia_core_proto::tendermint"),
            (".cosmos.ics23.v1", "::ics23"),
            (".google.protobuf.Any", "crate::any::Any"),
            (".google.protobuf", "::protobuf_wkt"),
        ],
        any_registry: true,
    },
];

/// Fields celestia-rs adds to the vendored celestia-core protos before
/// celestia-core and celestia-app know them, each with the
/// celestia-core-proto cargo feature that turns it on.
///
/// - The app-side schemas (`wire_table.rs`, `services.rs`) always leave
///   them out: Go celestia-app's `unknownproto` still rejects them in
///   transactions, so the Rust tx decoder must reject them too.
/// - celestia-core-proto decodes them only with the feature on. Off, the
///   field is not in its oneof's `tags`, so prost skips it as an unknown
///   field, as celestia-core's gogoproto `Unmarshal` does (a later field 4
///   must not replace an earlier, known oneof field).
const CORE_ONLY_FIELDS: &[(&str, u32, &str)] = &[
    // ML-DSA-65 consensus key (`bytes mldsa65 = 4`), from CometBFT v0.40.
    ("tendermint.crypto.PublicKey", 4, "mldsa65-consensus"),
];

fn is_core_only(message: &str, number: u32) -> bool {
    CORE_ONLY_FIELDS
        .iter()
        .any(|&(m, n, _)| m == message && n == number)
}

/// Puts each [`CORE_ONLY_FIELDS`] oneof tag of `package`'s messages behind
/// its feature: the oneof's `#[prost(..., tags = "...")]` becomes two
/// `cfg_attr`s, with and without the tag. The enum variant stays, so code
/// that matches on it builds either way; with the feature off, decoding
/// never produces it.
fn gate_core_only_oneof_tags(body: &str, package: &str) -> Result<String> {
    let mut out = body.to_owned();
    for &(full, number, feature) in CORE_ONLY_FIELDS {
        let Some((pkg, message)) = full.rsplit_once('.') else {
            continue;
        };
        if pkg != package {
            continue;
        }
        let head = format!("pub struct {message} {{\n");
        let start = out
            .find(&head)
            .with_context(|| format!("gen-proto: {full} not found"))?;
        let attr_start = start
            + head.len()
            + out[start + head.len()..]
                .find("#[prost(oneof = ")
                .with_context(|| format!("gen-proto: {full}: field {number} is not in a oneof"))?;
        let attr_end = attr_start + out[attr_start..].find('\n').unwrap_or(0);
        let attr = out[attr_start..attr_end].to_owned();
        let inner = attr
            .strip_prefix("#[prost(")
            .and_then(|a| a.strip_suffix(")]"))
            .with_context(|| format!("gen-proto: {full}: unexpected attribute {attr}"))?;
        let (before, tags) = inner
            .split_once("tags = \"")
            .with_context(|| format!("gen-proto: {full}: no tags in {attr}"))?;
        let tags = tags.trim_end_matches('"');
        let kept: Vec<&str> = tags
            .split(", ")
            .filter(|t| *t != number.to_string())
            .collect();
        anyhow::ensure!(
            kept.len() != tags.split(", ").count(),
            "gen-proto: {full}: no tag {number}"
        );
        let indent = &out[out[..attr_start].rfind('\n').map_or(0, |i| i + 1)..attr_start];
        let gated = format!(
            "#[cfg_attr(feature = \"{feature}\", prost({inner}))]\n\
             {indent}#[cfg_attr(not(feature = \"{feature}\"), prost({before}tags = \"{}\"))]",
            kept.join(", ")
        );
        out.replace_range(attr_start..attr_end, &gated);
    }
    Ok(out)
}

fn app_schema_fields(m: &prost_reflect::MessageDescriptor) -> Vec<prost_reflect::FieldDescriptor> {
    let mut fields: Vec<prost_reflect::FieldDescriptor> = m
        .fields()
        .filter(|f| !is_core_only(m.full_name(), f.number()))
        .collect();
    fields.sort_by_key(prost_reflect::FieldDescriptor::number);
    fields
}

#[expect(
    clippy::too_many_lines,
    reason = "one pass per target: collect protos, compile, run prost-build and pbjson-build"
)]
pub fn run(dry_run: bool) -> Result<()> {
    let root = repo_root()?;
    for target in TARGETS {
        let mut files = Vec::new();
        for src in target.sources {
            collect_protos(&root.join(src), &mut files)?;
        }
        files.sort();
        let out = root.join(target.out);
        println!("gen-proto: {} files -> {}", files.len(), out.display());
        if dry_run {
            continue;
        }
        let includes: Vec<PathBuf> = target.includes.iter().map(|i| root.join(i)).collect();
        let mut compiler =
            protox::Compiler::new(&includes).map_err(|e| anyhow::anyhow!("protox: {e:?}"))?;
        compiler.include_imports(true);
        compiler
            .open_files(&files)
            .map_err(|e| anyhow::anyhow!("protox: {e:?}"))?;
        let pool = compiler.descriptor_pool();
        let fds = compiler.file_descriptor_set();
        let fds_bytes = prost::Message::encode_to_vec(&fds);
        if out.exists() {
            std::fs::remove_dir_all(&out)?;
        }
        std::fs::create_dir_all(&out)?;
        let mut config = prost_build::Config::new();
        config.out_dir(&out);
        config.btree_map(["."]);
        config.include_file("mod.rs");
        for (proto, rust) in target.extern_paths {
            config.extern_path(*proto, *rust);
        }
        config.enable_type_names();
        config.compile_well_known_types();
        let packages: std::collections::BTreeSet<String> = fds
            .file
            .iter()
            .filter(|f| {
                target
                    .sources
                    .iter()
                    .any(|src| root.join(src).join(f.name()).exists())
            })
            .map(|f| f.package().to_owned())
            .collect();
        let messages: Vec<(String, String)> = fds
            .file
            .iter()
            .filter(|f| packages.contains(f.package()))
            .flat_map(|f| {
                f.message_type
                    .iter()
                    .map(move |m| (f.package().to_owned(), m.name().to_owned()))
            })
            .collect();
        config
            .compile_fds(fds)
            .context("prost-build code generation")?;

        let mut pbjson = pbjson_build::Builder::new();
        pbjson
            .register_descriptors(&fds_bytes)
            .context("pbjson descriptors")?
            .out_dir(&out)
            .preserve_proto_field_names()
            .btree_map(["."])
            .emit_fields();
        for (proto, rust) in target.extern_paths {
            pbjson.extern_path(*proto, *rust);
        }
        for entry in std::fs::read_dir(&out)? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "rs") {
                let body = std::fs::read_to_string(&path)?;
                let mut fixed = gogo_oneofs(&body);
                if let Some(package) = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_suffix(".rs"))
                {
                    fixed = gate_core_only_oneof_tags(&fixed, package)?;
                }
                if fixed != body {
                    std::fs::write(&path, fixed)?;
                }
            }
        }
        let selectors: Vec<String> = packages.iter().map(|p| format!(".{p}")).collect();
        pbjson.build(&selectors).context("pbjson code generation")?;
        // Attach the serde impls to each package module.
        for pkg in &packages {
            let rs = out.join(format!("{pkg}.rs"));
            let serde = format!("{pkg}.serde.rs");
            if rs.exists() && out.join(&serde).exists() {
                let mut body = std::fs::read_to_string(&rs)?;
                {
                    use std::fmt::Write as _;
                    writeln!(body, "include!(\"{serde}\");")?;
                }
                std::fs::write(&rs, body)?;
            }
        }
        if target.any_registry {
            write_registry(&out, &messages)?;
            write_signers(&out, &pool, &packages)?;
            write_wire_table(&out, &pool)?;
            write_services(&out, &pool, &packages)?;
        }
    }
    Ok(())
}

/// gogoproto oneofs: every oneof field is decoded through
/// `prost::GogoOneof` (each occurrence replaces the oneof, as the gogoproto
/// generated `Unmarshal` does; prost merges into a value of the same
/// variant), and its enum gets the `prost::gogo_oneof!` impl. prost emits
/// a message's nested module (`pub mod <message> {`) right after it, so
/// the impl goes at the top of the next such module.
fn gogo_oneofs(body: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(body.len() + 1024);
    let mut pending: std::collections::VecDeque<(String, String)> =
        std::collections::VecDeque::new();
    for line in body.split_inclusive('\n') {
        let mut line = line.to_owned();
        if let Some(i) = line.find("oneof = \"") {
            let start = i + "oneof = \"".len();
            let end = start + line[start..].find('"').unwrap_or(0);
            let path = line[start..end].to_owned();
            if let Some((m, e)) = path.split_once("::") {
                pending.push_back((m.to_owned(), e.to_owned()));
                line.replace_range(start..end, &format!("::prost::GogoOneof::<{path}>"));
            }
        }
        out.push_str(&line);
        let t = line.trim();
        if let Some((m, e)) = pending.front()
            && t == format!("pub mod {m} {{")
        {
            let indent = &line[..line.len() - line.trim_start().len()];
            let _ = writeln!(out, "{indent}    ::prost::gogo_oneof!({e});");
            pending.pop_front();
        }
    }
    assert!(
        pending.is_empty(),
        "gen-proto: oneof modules not found: {pending:?}"
    );
    out
}

/// Writes `registry.rs`: JSON <-> protobuf-bytes conversion keyed by
/// `Any` type URL, for every top-level message of the target's packages.
fn write_registry(out: &Path, messages: &[(String, String)]) -> Result<()> {
    use std::fmt::Write as _;
    let mut decode = String::new();
    let mut encode = String::new();
    for (pkg, name) in messages {
        use heck::ToUpperCamelCase as _;
        let module: Vec<String> = pkg
            .split('.')
            .map(heck::ToSnakeCase::to_snake_case)
            .collect();
        let path = format!(
            "crate::{}::{}",
            module.join("::"),
            name.to_upper_camel_case()
        );
        let url = format!("/{pkg}.{name}");
        writeln!(decode, "        {url:?} => json_to_bytes::<{path}>(value),")?;
        writeln!(encode, "        {url:?} => bytes_to_json::<{path}>(bytes),")?;
    }
    let src = format!(
        "// @generated by `cargo xtask gen-proto`. Do not edit.\n\
         /// Decodes the proto3-JSON form of the message named by `type_url`\n\
         /// into protobuf bytes. `None` for unknown type URLs.\n\
         pub fn json_to_any_value(type_url: &str, value: serde_json::Value) -> Option<Result<Vec<u8>, String>> {{\n\
             Some(match type_url {{\n{decode}        _ => return None,\n    }})\n}}\n\n\
         /// Encodes protobuf bytes of the message named by `type_url` as\n\
         /// proto3 JSON. `None` for unknown type URLs.\n\
         pub fn any_value_to_json(type_url: &str, bytes: &[u8]) -> Option<Result<serde_json::Value, String>> {{\n\
             Some(match type_url {{\n{encode}        _ => return None,\n    }})\n}}\n"
    );
    std::fs::write(out.join("registry.rs"), src)?;
    Ok(())
}

fn rust_path(full_name: &str, package: &str) -> String {
    use heck::ToUpperCamelCase as _;
    let module: Vec<String> = package
        .split('.')
        .map(heck::ToSnakeCase::to_snake_case)
        .collect();
    let rest = &full_name[package.len() + 1..];
    let mut parts: Vec<&str> = rest.split('.').collect();
    let last = parts.pop().unwrap_or_default();
    let mut path = format!("crate::{}", module.join("::"));
    for p in parts {
        path.push_str("::");
        path.push_str(&heck::ToSnakeCase::to_snake_case(p));
    }
    format!("{path}::{}", last.to_upper_camel_case())
}

fn fn_name(full_name: &str) -> String {
    format!("signers_{}", full_name.replace('.', "_").to_lowercase())
}

/// Writes `signers.rs`: `cosmos.msg.v1.signer` extraction per message type.
fn write_signers(
    out: &Path,
    pool: &prost_reflect::DescriptorPool,
    packages: &std::collections::BTreeSet<String>,
) -> Result<()> {
    use heck::ToSnakeCase as _;
    use prost_reflect::{Kind, Value};
    use std::fmt::Write as _;
    let Some(ext) = pool.get_extension_by_name("cosmos.msg.v1.signer") else {
        anyhow::bail!("cosmos.msg.v1.signer extension not found");
    };
    let signer_fields = |m: &prost_reflect::MessageDescriptor| -> Vec<String> {
        let opts = m.options();
        match opts.get_extension(&ext).as_ref() {
            Value::List(l) => l
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        }
    };
    let mut fns = String::new();
    let mut arms = String::new();
    let mut todo: Vec<prost_reflect::MessageDescriptor> = pool
        .all_messages()
        .filter(|m| packages.contains(m.package_name()) && !signer_fields(m).is_empty())
        .collect();
    let mut done = std::collections::BTreeSet::new();
    let roots: Vec<String> = todo.iter().map(|m| m.full_name().to_owned()).collect();
    while let Some(m) = todo.pop() {
        if !done.insert(m.full_name().to_owned()) {
            continue;
        }
        let ty = rust_path(m.full_name(), m.package_name());
        let mut body = String::new();
        for fname in signer_fields(&m) {
            let Some(f) = m.get_field_by_name(&fname) else {
                anyhow::bail!("{}: signer field {fname} missing", m.full_name());
            };
            let ident = match fname.to_snake_case().as_str() {
                "type" => "r#type".to_owned(),
                other => other.to_owned(),
            };
            match (f.kind(), f.is_list()) {
                (Kind::String, false) => {
                    writeln!(body, "    out.push(Signer::Str(m.{ident}.clone()));")?;
                }
                (Kind::String, true) => writeln!(
                    body,
                    "    for s in &m.{ident} {{ out.push(Signer::Str(s.clone())); }}"
                )?,
                (Kind::Bytes, false) => {
                    writeln!(body, "    out.push(Signer::Raw(m.{ident}.clone()));")?;
                }
                (Kind::Message(inner), list) => {
                    let inner_fn = fn_name(inner.full_name());
                    if list {
                        writeln!(body, "    for x in &m.{ident} {{ {inner_fn}(x, out); }}")?;
                    } else {
                        writeln!(
                            body,
                            "    if let Some(x) = &m.{ident} {{ {inner_fn}(x, out); }}"
                        )?;
                    }
                    todo.push(inner);
                }
                (k, l) => anyhow::bail!(
                    "{}: unsupported signer field kind {k:?} list={l}",
                    m.full_name()
                ),
            }
        }
        writeln!(
            fns,
            "fn {}(m: &{ty}, out: &mut Vec<Signer>) {{\n{body}}}\n",
            fn_name(m.full_name())
        )?;
    }
    let mut sorted_roots = roots;
    sorted_roots.sort();
    for full in &sorted_roots {
        let Some(m) = pool.get_message_by_name(full) else {
            continue;
        };
        let ty = rust_path(m.full_name(), m.package_name());
        writeln!(
            arms,
            "        \"/{full}\" => {{ let m = match <{ty} as prost::Message>::decode(bytes) {{ Ok(m) => m, Err(e) => return Some(Err(e)) }}; let mut out = Vec::new(); {}(&m, &mut out); out }}",
            fn_name(full)
        )?;
    }
    let src = format!(
        "// @generated by `cargo xtask gen-proto`. Do not edit.\n\n{fns}\
         /// Signers of Celestia's message named by `type_url` (per its\n\
         /// `cosmos.msg.v1.signer` option). `None` for messages without one.\n\
         fn get_builtin_signers(type_url: &str, bytes: &[u8]) -> Option<Result<Vec<Signer>, prost::DecodeError>> {{\n\
             Some(Ok(match type_url {{\n{arms}        _ => return None,\n    }}))\n}}\n"
    );
    std::fs::write(out.join("signers.rs"), src)?;
    Ok(())
}

/// Writes `wire_table.rs`: a compact schema of every message in the pool
/// (field numbers, descriptor types, nested message names and the gogoproto
/// options that change Go decoding), for wire-level validation that mirrors
/// Go's `unknownproto` and gogoproto-generated `Unmarshal` methods.
fn write_wire_table(out: &Path, pool: &prost_reflect::DescriptorPool) -> Result<()> {
    use prost_reflect::{Cardinality, Kind, Value};
    use std::fmt::Write as _;
    let ext = |name: &str| {
        pool.get_extension_by_name(name)
            .ok_or_else(|| anyhow::anyhow!("{name} extension not found"))
    };
    let nullable = ext("gogoproto.nullable")?;
    let customtype = ext("gogoproto.customtype")?;
    let stdtime = ext("gogoproto.stdtime")?;
    let stdduration = ext("gogoproto.stdduration")?;
    let mut messages: Vec<prost_reflect::MessageDescriptor> = pool.all_messages().collect();
    messages.sort_by(|a, b| a.full_name().cmp(b.full_name()));
    let mut body = String::new();
    for m in &messages {
        let fields = app_schema_fields(m);
        let mut fs = String::new();
        for f in &fields {
            let proto = f.field_descriptor_proto();
            let ty = proto.r#type.unwrap_or_default();
            let type_name = match f.kind() {
                Kind::Message(inner) => inner.full_name().to_owned(),
                Kind::Enum(inner) => inner.full_name().to_owned(),
                _ => String::new(),
            };
            let opts = f.options();
            let flag = |e: &prost_reflect::ExtensionDescriptor| {
                opts.has_extension(e) && matches!(opts.get_extension(e).as_ref(), Value::Bool(true))
            };
            let is_nullable = !opts.has_extension(&nullable)
                || matches!(opts.get_extension(&nullable).as_ref(), Value::Bool(true));
            let custom = if opts.has_extension(&customtype) {
                opts.get_extension(&customtype)
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            } else {
                String::new()
            };
            let oneof = match proto.oneof_index {
                Some(i) if !proto.proto3_optional() => i,
                _ => -1,
            };
            let flags = u8::from(f.cardinality() == Cardinality::Repeated)
                | u8::from(f.is_packed()) << 1
                | u8::from(flag(&stdtime)) << 2
                | u8::from(flag(&stdduration)) << 3
                | u8::from(is_nullable) << 4;
            write!(
                fs,
                "f({},{ty},{flags},{oneof},{type_name:?},{custom:?}),",
                f.number(),
            )?;
        }
        writeln!(
            body,
            "M{{name:{:?},map_entry:{},fields:&[{fs}]}},",
            m.full_name(),
            m.is_map_entry()
        )?;
    }
    let src = format!(
        "// @generated by `cargo xtask gen-proto`. Do not edit.\n\
         /// Every message in the schema, sorted by full name.\n\
         pub static MESSAGES: &[MessageInfo] = &[\n{body}];\n"
    );
    std::fs::write(out.join("wire_table.rs"), src)?;
    Ok(())
}

/// Writes `services.rs`: every unary query service method of the target's
/// packages (Msg services and streaming methods excluded) with its
/// `google.api.http` bindings, and a field-name schema of every message
/// (for the REST gateway's request parsing and JSON rendering).
#[expect(
    clippy::too_many_lines,
    reason = "renders services.rs in one pass so the output layout reads top to bottom"
)]
fn write_services(
    out: &Path,
    pool: &prost_reflect::DescriptorPool,
    packages: &std::collections::BTreeSet<String>,
) -> Result<()> {
    use prost_reflect::{Kind, Value};
    use std::fmt::Write as _;
    let http = pool
        .get_extension_by_name("google.api.http")
        .ok_or_else(|| anyhow::anyhow!("google.api.http extension not found"))?;
    let msg_service = pool
        .get_extension_by_name("cosmos.msg.v1.service")
        .ok_or_else(|| anyhow::anyhow!("cosmos.msg.v1.service extension not found"))?;
    let rule_of = |m: &prost_reflect::DynamicMessage| -> Option<(String, String, String)> {
        for verb in ["get", "put", "post", "delete", "patch"] {
            if m.has_field_by_name(verb) {
                let v = m.get_field_by_name(verb)?;
                return Some((
                    verb.to_uppercase(),
                    v.as_str()?.to_owned(),
                    m.get_field_by_name("body")?.as_str()?.to_owned(),
                ));
            }
        }
        None
    };
    let mut methods = Vec::new();
    for svc in pool.services() {
        if !packages.contains(svc.package_name()) {
            continue;
        }
        let opts = svc.options();
        if opts.has_extension(&msg_service)
            && matches!(opts.get_extension(&msg_service).as_ref(), Value::Bool(true))
        {
            continue;
        }
        for m in svc.methods() {
            if m.is_client_streaming() || m.is_server_streaming() {
                continue;
            }
            let mut rules = Vec::new();
            let mopts = m.options();
            if mopts.has_extension(&http)
                && let Value::Message(rule) = mopts.get_extension(&http).as_ref()
            {
                if let Some(r) = rule_of(rule) {
                    rules.push(r);
                }
                if let Some(Value::List(extra)) =
                    rule.get_field_by_name("additional_bindings").as_deref()
                {
                    for e in extra {
                        if let Value::Message(e) = e
                            && let Some(r) = rule_of(e)
                        {
                            rules.push(r);
                        }
                    }
                }
            }
            methods.push((
                format!("/{}/{}", svc.full_name(), m.name()),
                m.input().full_name().to_owned(),
                m.output().full_name().to_owned(),
                rules,
                methods.len(),
            ));
        }
    }
    methods.sort();
    let mut body = String::new();
    for (path, input, output, rules, order) in &methods {
        let mut rs = String::new();
        for (verb, pattern, b) in rules {
            write!(rs, "H{{method:{verb:?},pattern:{pattern:?},body:{b:?}}},")?;
        }
        writeln!(
            body,
            "Method{{path:{path:?},input:{input:?},output:{output:?},order:{order},http:&[{rs}]}},"
        )?;
    }
    let mut messages: Vec<prost_reflect::MessageDescriptor> = pool.all_messages().collect();
    messages.sort_by(|a, b| a.full_name().cmp(b.full_name()));
    let mut schema = String::new();
    for m in &messages {
        let mut fs = String::new();
        let fields = app_schema_fields(m);
        for f in &fields {
            let proto = f.field_descriptor_proto();
            let ty = proto.r#type.unwrap_or_default();
            let type_name = match f.kind() {
                Kind::Message(inner) => inner.full_name().to_owned(),
                Kind::Enum(inner) => inner.full_name().to_owned(),
                _ => String::new(),
            };
            let oneof = match proto.oneof_index {
                Some(_) if proto.proto3_optional() => 1,
                Some(_) => 2,
                None => 0,
            };
            write!(
                fs,
                "F{{name:{:?},json_name:{:?},number:{},ty:{ty},repeated:{},type_name:{type_name:?},oneof:{oneof}}},",
                f.name(),
                f.json_name(),
                f.number(),
                f.is_list() || f.is_map(),
            )?;
        }
        writeln!(
            schema,
            "Msg{{name:{:?},map_entry:{},fields:&[{fs}]}},",
            m.full_name(),
            m.is_map_entry()
        )?;
    }
    let src = format!(
        "// @generated by `cargo xtask gen-proto`. Do not edit.\n\
         /// Unary query methods, sorted by path.\n\
         pub static METHODS: &[Method] = &[\n{body}];\n\n\
         /// Field schema of every message, sorted by full name.\n\
         pub static SCHEMA: &[Msg] = &[\n{schema}];\n"
    );
    std::fs::write(out.join("services.rs"), src)?;
    Ok(())
}

fn collect_protos(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            collect_protos(&path, out)?;
        } else if path.extension().is_some_and(|e| e == "proto") {
            out.push(path);
        }
    }
    Ok(())
}

fn repo_root() -> Result<PathBuf> {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    Ok(manifest
        .parent()
        .context("xtask has a parent dir")?
        .to_path_buf())
}
