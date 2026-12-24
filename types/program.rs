//! Transaction programs.
//!
//! A transaction may carry a program, which its signatures cover, and a
//! payload, which they do not. The payload's items are pushed onto the stack
//! in order, then the program runs. The transaction is valid only if the
//! program ends with exactly one item on the stack, and that item is
//! [`TRUE`]. An empty program imposes no condition, and its payload must be
//! empty.
//!
//! The note's owners sign the program, so it can only restrict when their
//! own transaction is valid. It is how a pre-signed transaction can wait for
//! a height, or for someone to reveal a preimage.
//!
//! Each opcode is a single byte. Bytes that are not assigned an opcode make
//! the program succeed as soon as they are reached, so that a soft fork can
//! give them a meaning later. The mempool refuses programs that contain them.

use sha2::{Digest as _, Sha256};
use thiserror::Error;

/// `PUSH <len> <bytes>`: push the `len` (one byte) bytes that follow
pub const OP_PUSH: u8 = 0x01;
/// Pop `x`, push `SHA256(x)`
pub const OP_SHA256: u8 = 0x02;
/// Pop `a` and `b`, push whether they are equal
pub const OP_EQUAL: u8 = 0x03;
/// Pop `n`, which must be 4 bytes (`u32`, little-endian). Push whether the
/// block that includes the transaction is at height `n` or later.
pub const OP_MIN_HEIGHT: u8 = 0x04;
/// Pop two booleans, push whether both are true
pub const OP_AND: u8 = 0x05;
/// Pop two booleans, push whether either is true
pub const OP_OR: u8 = 0x06;
/// Push a copy of the top item
pub const OP_DUP: u8 = 0x07;
/// Swap the top two items
pub const OP_SWAP: u8 = 0x08;
/// Pop the top item
pub const OP_DROP: u8 = 0x09;

/// The boolean true
pub const TRUE: &[u8] = &[1];
/// The boolean false
pub const FALSE: &[u8] = &[];

/// Largest item that a payload may contain. `PUSH` cannot push larger ones
/// either.
pub const MAX_ITEM_SIZE: usize = u8::MAX as usize;
/// Most items that a payload may contain
pub const MAX_PAYLOAD_ITEMS: usize = 16;
/// Most items that the stack may hold at any time
pub const MAX_STACK_ITEMS: usize = 64;

#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum Error {
    #[error("`{opcode:#04x}` at {position} needs {needed} stack items")]
    StackUnderflow {
        opcode: u8,
        position: usize,
        needed: usize,
    },
    #[error(
        "`{opcode:#04x}` at {position} grows the stack past \
             {MAX_STACK_ITEMS} items"
    )]
    StackOverflow { opcode: u8, position: usize },
    #[error("`PUSH` at {position} is cut short")]
    TruncatedPush { position: usize },
    #[error("operand of `{opcode:#04x}` at {position} is not a boolean")]
    NotBoolean { opcode: u8, position: usize },
    #[error("operand of `MIN_HEIGHT` at {position} is not 4 bytes")]
    InvalidHeight { position: usize },
    #[error("the program ends with {items} stack items, expected `TRUE`")]
    Unsatisfied { items: usize },
    #[error("an empty program must have an empty payload")]
    PayloadWithoutProgram,
    #[error("payload has {items} items, the maximum is {MAX_PAYLOAD_ITEMS}")]
    PayloadTooLong { items: usize },
    #[error(
        "payload item {index} is {size} bytes, the maximum is {MAX_ITEM_SIZE}"
    )]
    PayloadItemTooLarge { index: usize, size: usize },
}

/// `SHA256 PUSH 32 <hash> EQUAL`: the payload must be a preimage of `hash`
pub fn hashlock(hash: &[u8; 32]) -> Vec<u8> {
    let mut program = vec![OP_SHA256, OP_PUSH, 32];
    program.extend_from_slice(hash);
    program.push(OP_EQUAL);
    program
}

/// `PUSH 4 <height> MIN_HEIGHT`: the transaction cannot be included before
/// `height`
pub fn timelock(height: u32) -> Vec<u8> {
    let mut program = vec![OP_PUSH, 4];
    program.extend_from_slice(&height.to_le_bytes());
    program.push(OP_MIN_HEIGHT);
    program
}

/// `hashlock(hash) timelock(height) OR`: either a preimage of `hash`, or
/// waiting until `height`. Two pre-signed transactions, one with each half,
/// do the same without leaving the preimage malleable once the timelock
/// passes.
pub fn htlc(hash: &[u8; 32], height: u32) -> Vec<u8> {
    let mut program = hashlock(hash);
    program.extend(timelock(height));
    program.push(OP_OR);
    program
}

/// What the program can see of the chain
#[derive(Clone, Copy, Debug)]
pub struct Context {
    /// Height of the block that includes the transaction
    pub height: u32,
}

fn boolean(value: bool) -> Vec<u8> {
    if value { TRUE } else { FALSE }.to_vec()
}

/// Whether the program contains a byte that is not assigned an opcode, which
/// consensus treats as success. Relay refuses such programs: they are
/// reserved for future soft forks.
/// `None` if the program cannot be decoded.
pub fn uses_unassigned_opcode(program: &[u8]) -> Option<bool> {
    let mut position = 0;
    while let Some(&opcode) = program.get(position) {
        match opcode {
            OP_PUSH => {
                let len = *program.get(position + 1)? as usize;
                position += 2 + len;
                if position > program.len() {
                    return None;
                }
            }
            OP_SHA256 | OP_EQUAL | OP_MIN_HEIGHT | OP_AND | OP_OR | OP_DUP
            | OP_SWAP | OP_DROP => position += 1,
            _ => return Some(true),
        }
    }
    Some(false)
}

/// Check that the payload satisfies the program
pub fn verify(
    program: &[u8],
    payload: &[Vec<u8>],
    context: Context,
) -> Result<(), Error> {
    if payload.len() > MAX_PAYLOAD_ITEMS {
        return Err(Error::PayloadTooLong {
            items: payload.len(),
        });
    }
    if let Some((index, item)) = payload
        .iter()
        .enumerate()
        .find(|(_, item)| item.len() > MAX_ITEM_SIZE)
    {
        return Err(Error::PayloadItemTooLarge {
            index,
            size: item.len(),
        });
    }
    if program.is_empty() {
        return if payload.is_empty() {
            Ok(())
        } else {
            Err(Error::PayloadWithoutProgram)
        };
    }
    let mut stack: Vec<Vec<u8>> = payload.to_vec();
    let mut position = 0;
    while let Some(&opcode) = program.get(position) {
        let pop = |stack: &mut Vec<Vec<u8>>, needed: usize| {
            if stack.len() < needed {
                return Err(Error::StackUnderflow {
                    opcode,
                    position,
                    needed,
                });
            }
            Ok(stack.split_off(stack.len() - needed))
        };
        let pop_boolean = |item: &[u8]| match item {
            TRUE => Ok(true),
            FALSE => Ok(false),
            _ => Err(Error::NotBoolean { opcode, position }),
        };
        match opcode {
            OP_PUSH => {
                let truncated = Error::TruncatedPush { position };
                let len = *program.get(position + 1).ok_or(truncated.clone())?
                    as usize;
                let start = position + 2;
                let item = program.get(start..start + len).ok_or(truncated)?;
                stack.push(item.to_vec());
                if stack.len() > MAX_STACK_ITEMS {
                    return Err(Error::StackOverflow { opcode, position });
                }
                position = start + len;
                continue;
            }
            OP_SHA256 => {
                let [x] = <[_; 1]>::try_from(pop(&mut stack, 1)?)
                    .expect("popped one item");
                stack.push(Sha256::digest(&x).to_vec());
            }
            OP_EQUAL => {
                let [a, b] = <[_; 2]>::try_from(pop(&mut stack, 2)?)
                    .expect("popped two items");
                stack.push(boolean(a == b));
            }
            OP_MIN_HEIGHT => {
                let [n] = <[_; 1]>::try_from(pop(&mut stack, 1)?)
                    .expect("popped one item");
                let n = <[u8; 4]>::try_from(n.as_slice())
                    .map_err(|_| Error::InvalidHeight { position })?;
                stack.push(boolean(context.height >= u32::from_le_bytes(n)));
            }
            OP_AND | OP_OR => {
                let [a, b] = <[_; 2]>::try_from(pop(&mut stack, 2)?)
                    .expect("popped two items");
                let (a, b) = (pop_boolean(&a)?, pop_boolean(&b)?);
                stack.push(boolean(if opcode == OP_AND {
                    a && b
                } else {
                    a || b
                }));
            }
            OP_DUP => {
                let [x] = <[_; 1]>::try_from(pop(&mut stack, 1)?)
                    .expect("popped one item");
                stack.push(x.clone());
                stack.push(x);
            }
            OP_SWAP => {
                let [a, b] = <[_; 2]>::try_from(pop(&mut stack, 2)?)
                    .expect("popped two items");
                stack.push(b);
                stack.push(a);
            }
            OP_DROP => {
                pop(&mut stack, 1)?;
            }
            // Reserved for soft forks
            _ => return Ok(()),
        }
        if stack.len() > MAX_STACK_ITEMS {
            return Err(Error::StackOverflow { opcode, position });
        }
        position += 1;
    }
    match stack.as_slice() {
        [item] if item == TRUE => Ok(()),
        _ => Err(Error::Unsatisfied { items: stack.len() }),
    }
}

#[cfg(test)]
mod tests {
    use sha2::{Digest as _, Sha256};

    use super::{
        Context, Error, MAX_STACK_ITEMS, OP_AND, OP_DROP, OP_DUP, OP_EQUAL,
        OP_MIN_HEIGHT, OP_OR, OP_PUSH, OP_SHA256, OP_SWAP,
        uses_unassigned_opcode, verify,
    };

    const AT_100: Context = Context { height: 100 };

    fn push(bytes: &[u8]) -> Vec<u8> {
        let mut out = vec![OP_PUSH, bytes.len() as u8];
        out.extend_from_slice(bytes);
        out
    }

    fn hashlock(hash: &[u8]) -> Vec<u8> {
        let mut program = vec![OP_SHA256];
        program.extend(push(hash));
        program.push(OP_EQUAL);
        program
    }

    fn timelock(height: u32) -> Vec<u8> {
        let mut program = push(&height.to_le_bytes());
        program.push(OP_MIN_HEIGHT);
        program
    }

    #[test]
    fn empty_program() {
        assert_eq!(verify(&[], &[], AT_100), Ok(()));
        assert_eq!(
            verify(&[], &[vec![1]], AT_100),
            Err(Error::PayloadWithoutProgram)
        );
    }

    #[test]
    fn hashlock_needs_the_preimage() {
        let preimage = [7u8; 32];
        let program = hashlock(&Sha256::digest(preimage));
        assert_eq!(verify(&program, &[preimage.to_vec()], AT_100), Ok(()));
        assert!(matches!(
            verify(&program, &[vec![8; 32]], AT_100),
            Err(Error::Unsatisfied { items: 1 })
        ));
        assert!(matches!(
            verify(&program, &[], AT_100),
            Err(Error::StackUnderflow { .. })
        ));
        // Extra items are left over
        assert!(matches!(
            verify(&program, &[vec![], preimage.to_vec()], AT_100),
            Err(Error::Unsatisfied { items: 2 })
        ));
    }

    #[test]
    fn timelock_waits_for_the_height() {
        assert_eq!(verify(&timelock(100), &[], AT_100), Ok(()));
        assert!(verify(&timelock(101), &[], AT_100).is_err());
        let mut program = push(&[100, 0, 0]);
        program.push(OP_MIN_HEIGHT);
        assert!(matches!(
            verify(&program, &[], AT_100),
            Err(Error::InvalidHeight { .. })
        ));
    }

    #[test]
    fn and_or() {
        let preimage = [7u8; 32];
        let hash = Sha256::digest(preimage);
        let combine = |op| {
            let mut program = hashlock(&hash);
            program.extend(timelock(101));
            program.push(op);
            program
        };
        let and = combine(OP_AND);
        let or = combine(OP_OR);
        let right = [preimage.to_vec()];
        let wrong = [vec![0]];
        assert!(verify(&and, &right, AT_100).is_err());
        assert_eq!(verify(&and, &right, Context { height: 101 }), Ok(()));
        assert_eq!(verify(&or, &right, AT_100), Ok(()));
        assert!(verify(&or, &wrong, AT_100).is_err());
        assert_eq!(verify(&or, &wrong, Context { height: 101 }), Ok(()));
        // Only booleans
        let mut program = push(&[2]);
        program.extend(push(&[1]));
        program.push(OP_AND);
        assert!(matches!(
            verify(&program, &[], AT_100),
            Err(Error::NotBoolean { .. })
        ));
    }

    #[test]
    fn unassigned_opcodes_succeed() {
        let mut program = timelock(1000);
        program.push(0xff);
        assert_eq!(uses_unassigned_opcode(&program), Some(true));
        // Succeeds as soon as it is reached, even with nothing after it
        assert_eq!(verify(&[0xff, OP_PUSH], &[], AT_100), Ok(()));
        assert_eq!(verify(&[0x00], &[], AT_100), Ok(()));
        // but not if something before it fails
        assert!(verify(&[OP_SHA256, 0xff], &[], AT_100).is_err());
        assert_eq!(uses_unassigned_opcode(&timelock(1)), Some(false));
        assert_eq!(uses_unassigned_opcode(&[OP_PUSH, 3, 0]), None);
    }

    #[test]
    fn stack_management() {
        // Two hashes of the same preimage: DUP keeps a copy for the second
        let preimage = [7u8; 32];
        let hash = Sha256::digest(preimage);
        let double_hash = Sha256::digest(hash);
        let mut program = vec![OP_DUP, OP_SHA256];
        program.extend(push(&hash));
        program.push(OP_EQUAL);
        program.extend([OP_SWAP, OP_SHA256, OP_SHA256]);
        program.extend(push(&double_hash));
        program.extend([OP_EQUAL, OP_AND]);
        assert_eq!(verify(&program, &[preimage.to_vec()], AT_100), Ok(()));
        // DROP discards an item
        let mut program = timelock(100);
        program.extend(push(b"junk"));
        program.push(OP_DROP);
        assert_eq!(verify(&program, &[], AT_100), Ok(()));
        // SWAP order
        let mut program = push(&[1]);
        program.extend(push(&[2]));
        program.push(OP_SWAP);
        program.extend(push(&[2]));
        program.extend([OP_EQUAL, OP_SWAP, OP_DROP]);
        assert!(verify(&program, &[], AT_100).is_err());
        let mut program = push(&[1]);
        program.extend(push(&[2]));
        program.extend([OP_SWAP, OP_DROP]);
        program.extend(push(&[2]));
        program.push(OP_EQUAL);
        assert_eq!(verify(&program, &[], AT_100), Ok(()));
        for op in [OP_DUP, OP_DROP] {
            assert!(matches!(
                verify(&[op], &[], AT_100),
                Err(Error::StackUnderflow { .. })
            ));
        }
        assert!(matches!(
            verify(&[OP_SWAP], &[vec![]], AT_100),
            Err(Error::StackUnderflow { .. })
        ));
    }

    #[test]
    fn stack_is_bounded() {
        let mut program = push(&[1]);
        program.extend([OP_DUP; MAX_STACK_ITEMS - 1]);
        program.extend([OP_AND; MAX_STACK_ITEMS - 1]);
        assert_eq!(verify(&program, &[], AT_100), Ok(()));
        program.insert(3, OP_DUP);
        assert!(matches!(
            verify(&program, &[], AT_100),
            Err(Error::StackOverflow { .. })
        ));
    }

    #[test]
    fn truncated_push() {
        assert!(matches!(
            verify(&[OP_PUSH], &[], AT_100),
            Err(Error::TruncatedPush { position: 0 })
        ));
        assert!(matches!(
            verify(&[OP_PUSH, 2, 1], &[], AT_100),
            Err(Error::TruncatedPush { position: 0 })
        ));
    }
}
