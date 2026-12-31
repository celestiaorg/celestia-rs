//! Decode registered message fields while retaining only the levels a
//! signer option can reach. The rest of the payload still needs validation.

use super::{DynamicMessage, FieldDescriptor, Kind, MessageDescriptor, SIGNER_DEPTH_MAX, Value};
use prost_reflect::ReflectMessage as _;
use prost_reflect::prost::encoding::{DecodeContext, WireType, decode_key};
use prost_reflect::prost::{DecodeError, Message, decode_length_delimiter};

// protobuf-go counts the root message against DefaultRecursionLimit.
const MESSAGE_DEPTH_MAX: usize = 10_000;

struct Parent<'a> {
    message: DynamicMessage,
    field: FieldDescriptor,
    rest: &'a [u8],
}

impl Parent<'_> {
    fn attach(&mut self, child: DynamicMessage) -> Result<(), DecodeError> {
        let value = Value::Message(child);
        if self.field.is_list() {
            let Value::List(list) = self.message.get_field_mut(&self.field) else {
                return Err(DecodeError::new("invalid repeated message"));
            };
            list.push(value);
        } else {
            self.message
                .try_set_field(&self.field, value)
                .map_err(|_| DecodeError::new("invalid embedded message"))?;
        }
        Ok(())
    }
}

// Registered message fields are length-delimited. Let prost handle
// scalar, packed, unknown and group fields with its usual wire checks.
fn child_type(
    message: &DynamicMessage,
    number: u32,
    wire: WireType,
) -> Option<(FieldDescriptor, MessageDescriptor)> {
    if wire != WireType::LengthDelimited {
        return None;
    }
    let field = message.descriptor().get_field(number)?;
    if field.is_group() || field.is_map() {
        return None;
    }
    match field.kind() {
        Kind::Message(child) => Some((field, child)),
        _ => None,
    }
}

pub(super) fn decode(
    descriptor: MessageDescriptor,
    mut input: &[u8],
) -> Result<DynamicMessage, DecodeError> {
    let mut message = DynamicMessage::new(descriptor);
    let mut parents: Vec<Parent<'_>> = Vec::new();
    // Each step consumes a field header or pops a suspended parent.
    loop {
        if input.is_empty() {
            let Some(mut parent) = parents.pop() else {
                return Ok(message);
            };
            // Keep the final level of siblings too. A oneof message can
            // displace a scalar signer at the deepest permitted level.
            if parents.len() <= SIGNER_DEPTH_MAX {
                parent.attach(message)?;
            }
            message = parent.message;
            input = parent.rest;
            continue;
        }

        let (number, wire) = decode_key(&mut input)?;
        let Some((field, child)) = child_type(&message, number, wire) else {
            message.merge_field(number, wire, &mut input, DecodeContext::default())?;
            continue;
        };
        let length = decode_length_delimiter(&mut input)?;
        let (payload, rest) = input
            .split_at_checked(length)
            .ok_or_else(|| DecodeError::new("buffer underflow"))?;
        if parents.len() + 1 >= MESSAGE_DEPTH_MAX {
            return Err(DecodeError::new("exceeded maximum recursion depth"));
        }
        // Multiple occurrences of a singular message merge in wire order.
        // Repeated messages each start empty.
        let mut nested = DynamicMessage::new(child);
        if !field.is_list()
            && let Some(Value::Message(existing)) = message.take_field(&field)
        {
            nested = existing;
        }
        parents.push(Parent {
            message,
            field,
            rest,
        });
        message = nested;
        input = payload;
    }
}
