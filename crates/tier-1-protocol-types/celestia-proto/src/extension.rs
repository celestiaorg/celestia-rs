//! Messages that another chain adds to Celestia's.
//!
//! The decoder, the signer check and the amino JSON sign mode read Celestia's
//! messages from tables generated at build time. A program that runs another
//! chain with these crates [`register`]s that chain's own `.proto` files, and
//! the same code then handles its messages. Handlers are the program's own
//! (`sdk::router::MsgRouter`).
//!
//! A registered message is decoded like one that has only a gogoproto Go
//! type, which chain modules outside the Cosmos SDK normally have.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use prost_reflect::{
    Cardinality, DescriptorPool, DynamicMessage, ExtensionDescriptor, FieldDescriptor, Kind,
    MessageDescriptor, Value,
};

use crate::signers::Signer;
use crate::wire_table::{self, FieldInfo, MessageInfo};

/// Nested messages that a signer option may lead through.
const SIGNER_DEPTH_MAX: usize = 8;

/// A registered set of messages.
#[derive(Debug)]
pub struct Extension {
    descriptors: &'static [u8],
    pool: DescriptorPool,
    /// Sorted by name.
    messages: Vec<MessageInfo>,
    signer: ExtensionDescriptor,
}

static EXTENSION: OnceLock<Option<Extension>> = OnceLock::new();

/// Adds the messages of `descriptors` to this process: an encoded
/// `FileDescriptorSet` with all imports and with custom options, as `protox`
/// or `protoc --include_imports` writes it. Call it at startup.
///
/// Messages with a `cosmos.msg.v1.signer` option can be sent in transactions.
/// A message that Celestia has too stays Celestia's.
///
/// # Errors
///
/// Fails if the descriptors are not usable, or if other messages are already
/// registered or the tables are already in use without these.
pub fn register(descriptors: &'static [u8]) -> Result<(), String> {
    let new = Extension::new(descriptors)?;
    let current = EXTENSION.get_or_init(|| Some(new));
    match current {
        Some(current) if current.descriptors == descriptors => Ok(()),
        Some(_) => Err("other messages are already registered".into()),
        None => Err("messages must be registered before any is decoded".into()),
    }
}

/// The registered messages.
#[must_use]
pub fn extension() -> Option<&'static Extension> {
    EXTENSION.get_or_init(|| None).as_ref()
}

impl Extension {
    fn new(descriptors: &'static [u8]) -> Result<Self, String> {
        let pool = DescriptorPool::decode(descriptors).map_err(|e| e.to_string())?;
        let signer = option(&pool, "cosmos.msg.v1.signer")?;
        let mut messages = message_infos(&pool)?;
        messages.retain(|message| wire_table::builtin(message.name).is_none());
        for message in &messages {
            if message.map_entry {
                return Err(format!("{}: map fields are not supported", message.name));
            }
        }
        let extension = Self {
            descriptors,
            pool,
            messages,
            signer,
        };
        for message in &extension.messages {
            if let Some(descriptor) = extension.pool.get_message_by_name(message.name) {
                check_signers(&descriptor, &extension.signer, SIGNER_DEPTH_MAX)?;
                if !signer_fields(&descriptor, &extension.signer).is_empty() {
                    check_no_any(descriptor)?;
                }
            }
        }
        Ok(extension)
    }

    /// The descriptors, including those of all imports.
    #[must_use]
    pub fn pool(&self) -> &DescriptorPool {
        &self.pool
    }

    /// The message with this full name, unless Celestia has it.
    #[must_use]
    pub fn message(&self, name: &str) -> Option<&MessageInfo> {
        self.messages
            .binary_search_by(|message| message.name.cmp(name))
            .ok()
            .map(|i| &self.messages[i])
    }

    fn descriptor(&self, type_url: &str) -> Option<MessageDescriptor> {
        let name = self.message(type_url.strip_prefix('/')?)?.name;
        self.pool.get_message_by_name(name)
    }

    /// Whether the message can be sent in a transaction.
    #[must_use]
    pub fn is_msg(&self, type_url: &str) -> bool {
        self.descriptor(type_url)
            .is_some_and(|message| !signer_fields(&message, &self.signer).is_empty())
    }

    /// What `dynamicpb` rejects in bytes that gogoproto accepted. `None` for a
    /// message that is not registered.
    pub(crate) fn check(&self, type_url: &str, value: &[u8]) -> Option<Result<(), String>> {
        let descriptor = self.descriptor(type_url)?;
        let decoded = DynamicMessage::decode(descriptor, value);
        Some(decoded.map(|_| ()).map_err(|e| e.to_string()))
    }

    /// The message's signers. `None` for a message without any.
    pub(crate) fn signers(
        &self,
        type_url: &str,
        value: &[u8],
    ) -> Option<Result<Vec<Signer>, prost_reflect::prost::DecodeError>> {
        if !self.is_msg(type_url) {
            return None;
        }
        let descriptor = self.descriptor(type_url)?;
        Some(DynamicMessage::decode(descriptor, value).map(|message| {
            let mut signers = vec![];
            read_signers(&message, &self.signer, SIGNER_DEPTH_MAX, &mut signers);
            signers
        }))
    }
}

fn option(pool: &DescriptorPool, name: &str) -> Result<ExtensionDescriptor, String> {
    pool.get_extension_by_name(name)
        .ok_or_else(|| format!("the descriptors do not have the option {name}"))
}

fn signer_fields(message: &MessageDescriptor, signer: &ExtensionDescriptor) -> Vec<String> {
    let options = message.options();
    match options.get_extension(signer).as_ref() {
        Value::List(names) => names
            .iter()
            .filter_map(|name| name.as_str().map(str::to_owned))
            .collect(),
        _ => vec![],
    }
}

/// Checks that [`read_signers`] can read the message's signers.
fn check_signers(
    message: &MessageDescriptor,
    signer: &ExtensionDescriptor,
    depth: usize,
) -> Result<(), String> {
    for name in signer_fields(message, signer) {
        let supported = match message.get_field_by_name(&name).map(|field| field.kind()) {
            Some(Kind::String | Kind::Bytes) => true,
            Some(Kind::Message(inner)) if depth > 0 => {
                check_signers(&inner, signer, depth - 1)?;
                !signer_fields(&inner, signer).is_empty()
            }
            _ => false,
        };
        if !supported {
            let message = message.full_name();
            return Err(format!("{message}: signer field {name} is not supported"));
        }
    }
    Ok(())
}

/// The decoder knows which interface an `Any` must implement only for
/// Celestia's messages.
fn check_no_any(message: MessageDescriptor) -> Result<(), String> {
    let name = message.full_name().to_owned();
    let mut seen = BTreeSet::from([name.clone()]);
    let mut waiting = vec![message];
    while let Some(message) = waiting.pop() {
        for field in message.fields() {
            let Kind::Message(inner) = field.kind() else {
                continue;
            };
            if inner.full_name() == "google.protobuf.Any" {
                return Err(format!("{name}: an Any is not supported in it"));
            }
            if seen.insert(inner.full_name().to_owned()) {
                waiting.push(inner);
            }
        }
    }
    Ok(())
}

fn read_signers(
    message: &DynamicMessage,
    signer: &ExtensionDescriptor,
    depth: usize,
    signers: &mut Vec<Signer>,
) {
    use prost_reflect::ReflectMessage as _;
    for name in signer_fields(&message.descriptor(), signer) {
        let Some(field) = message.get_field_by_name(&name) else {
            continue;
        };
        let values = match field.as_ref() {
            Value::List(values) => values.as_slice(),
            value => std::slice::from_ref(value),
        };
        for value in values {
            match value {
                Value::String(address) => {
                    let address = gostr::from_go_bytes(address.as_bytes()).into_owned();
                    signers.push(Signer::Str(address));
                }
                Value::Bytes(address) => signers.push(Signer::Raw(address.to_vec())),
                Value::Message(inner) if depth > 0 => {
                    read_signers(inner, signer, depth - 1, signers);
                }
                _ => {}
            }
        }
    }
}

/// What [`wire_table`] has for every message of `pool`, sorted by name.
///
/// # Errors
///
/// Fails if `pool` does not have the gogoproto options.
pub fn message_infos(pool: &DescriptorPool) -> Result<Vec<MessageInfo>, String> {
    let nullable = option(pool, "gogoproto.nullable")?;
    let custom_type = option(pool, "gogoproto.customtype")?;
    let std_time = option(pool, "gogoproto.stdtime")?;
    let std_duration = option(pool, "gogoproto.stdduration")?;
    let field_info = |field: &FieldDescriptor| {
        let proto = field.field_descriptor_proto();
        let options = field.options();
        // `None` if the option is not set.
        let flag = |option: &ExtensionDescriptor| {
            options
                .has_extension(option)
                .then(|| options.get_extension(option).as_bool().unwrap_or(false))
        };
        let custom = options.get_extension(&custom_type);
        FieldInfo {
            number: field.number(),
            ty: u8::try_from(proto.r#type.unwrap_or_default()).unwrap_or_default(),
            repeated: field.cardinality() == Cardinality::Repeated,
            packed: field.is_packed(),
            type_name: match field.kind() {
                Kind::Message(message) => leak(message.full_name()),
                Kind::Enum(kind) => leak(kind.full_name()),
                _ => "",
            },
            custom: leak(custom.as_str().unwrap_or_default()),
            std_time: flag(&std_time).unwrap_or(false),
            std_duration: flag(&std_duration).unwrap_or(false),
            nullable: flag(&nullable).unwrap_or(true),
            oneof: match proto.oneof_index {
                Some(index) if !proto.proto3_optional() => index,
                _ => -1,
            },
        }
    };
    let mut messages: Vec<_> = pool
        .all_messages()
        .map(|message| {
            let mut fields: Vec<_> = message.fields().map(|field| field_info(&field)).collect();
            fields.sort_by_key(|field| field.number);
            MessageInfo {
                name: leak(message.full_name()),
                map_entry: message.is_map_entry(),
                fields: Vec::leak(fields),
            }
        })
        .collect();
    messages.sort_by_key(|message| message.name);
    Ok(messages)
}

/// The tables live as long as the process.
fn leak(text: &str) -> &'static str {
    if text.is_empty() {
        return "";
    }
    String::leak(text.to_owned())
}
