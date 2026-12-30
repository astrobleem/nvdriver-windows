//! Typed, read-only GM200 graphics startup table records. The three record
//! layouts follow Nouveau v6.12 nvkm/engine/gr/gk20a.c. This source parser is
//! restricted to the exact supported table sizes of the official GM200
//! component set (Debian firmware-nvidia-graphics 20250410-2). File geometry
//! neither authenticates contents nor authorizes register programming.
use nv_win_abi::NvStatus;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphicsTableRole {
    NonContext,
    Context,
    Bundle,
    Method,
}
impl GraphicsTableRole {
    fn geometry(self) -> (usize, usize) {
        match self {
            Self::NonContext => (1440, 8),
            Self::Context => (5592, 12),
            Self::Bundle => (7616, 8),
            Self::Method => (10800, 8),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphicsTableRecord {
    NonContext {
        address: u32,
        value: u32,
    },
    Context {
        address: u32,
        index: u32,
        value: u32,
    },
    Bundle {
        selector: u32,
        value: u32,
    },
    Method {
        class: u16,
        method: u32,
        value: u32,
    },
}

pub struct GraphicsTable<'a> {
    role: GraphicsTableRole,
    bytes: &'a [u8],
    method_groups: usize,
}

fn word(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}
fn record(role: GraphicsTableRole, bytes: &[u8]) -> GraphicsTableRecord {
    let a = word(bytes, 0);
    let b = word(bytes, 4);
    match role {
        GraphicsTableRole::NonContext => GraphicsTableRecord::NonContext {
            address: a,
            value: b,
        },
        GraphicsTableRole::Context => GraphicsTableRecord::Context {
            address: a,
            index: b,
            value: word(bytes, 8),
        },
        GraphicsTableRole::Bundle => GraphicsTableRecord::Bundle {
            selector: a,
            value: b,
        },
        GraphicsTableRole::Method => GraphicsTableRecord::Method {
            class: a as u16,
            method: (a & 0xffff_0000) >> 14,
            value: b,
        },
    }
}

impl<'a> GraphicsTable<'a> {
    pub fn inspect(role: GraphicsTableRole, bytes: &'a [u8]) -> Result<Self, NvStatus> {
        let (expected, width) = role.geometry();
        if bytes.len() != expected || bytes.len() % width != 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let mut groups = 0usize;
        let mut previous = 0u16;
        for raw in bytes.chunks_exact(width) {
            match record(role, raw) {
                GraphicsTableRecord::NonContext { address, .. }
                | GraphicsTableRecord::Context { address, .. }
                    if address & 3 != 0 =>
                {
                    return Err(NvStatus::INVALID_ARGUMENT)
                }
                GraphicsTableRecord::Method { class, .. } => {
                    if class == 0 {
                        return Err(NvStatus::INVALID_ARGUMENT);
                    }
                    if class != previous {
                        groups += 1;
                        previous = class;
                        // The published consumer has a fixed 16-slot class
                        // table and reserves the final slot for termination.
                        if groups >= 16 {
                            return Err(NvStatus::INVALID_ARGUMENT);
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(Self {
            role,
            bytes,
            method_groups: groups,
        })
    }
    pub fn len(&self) -> usize {
        self.bytes.len() / self.role.geometry().1
    }
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
    pub fn method_groups(&self) -> usize {
        self.method_groups
    }
    pub fn records(&self) -> impl Iterator<Item = GraphicsTableRecord> + '_ {
        self.bytes
            .chunks_exact(self.role.geometry().1)
            .map(|chunk| record(self.role, chunk))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gm200_gr_tables_reject_swap_and_preserve_context_index_and_method_class() {
        let mut context = [0u8; 5592];
        context[4..8].copy_from_slice(&42u32.to_le_bytes());
        let mut method = [0u8; 10800];
        for raw in method.chunks_exact_mut(8) {
            raw[..4].copy_from_slice(&0x0012_0034u32.to_le_bytes());
        }
        let c = GraphicsTable::inspect(GraphicsTableRole::Context, &context).unwrap();
        assert_eq!(c.len(), 466);
        assert_eq!(
            c.records().next(),
            Some(GraphicsTableRecord::Context {
                address: 0,
                index: 42,
                value: 0
            })
        );
        let m = GraphicsTable::inspect(GraphicsTableRole::Method, &method).unwrap();
        assert_eq!(m.len(), 1350);
        assert_eq!(m.method_groups(), 1);
        assert_eq!(
            m.records().next(),
            Some(GraphicsTableRecord::Method {
                class: 0x34,
                method: 0x48,
                value: 0
            })
        );
        assert!(GraphicsTable::inspect(GraphicsTableRole::Context, &method).is_err());
        assert!(GraphicsTable::inspect(GraphicsTableRole::Method, &context).is_err());
        assert!(GraphicsTable::inspect(GraphicsTableRole::Context, &context[..5591]).is_err());
        let bundle = [0u8; 7616];
        let nc = [0u8; 1440];
        assert_eq!(
            GraphicsTable::inspect(GraphicsTableRole::Bundle, &bundle)
                .unwrap()
                .len(),
            952
        );
        assert_eq!(
            GraphicsTable::inspect(GraphicsTableRole::NonContext, &nc)
                .unwrap()
                .len(),
            180
        );
        assert!(GraphicsTable::inspect(GraphicsTableRole::Bundle, &nc).is_err());
        assert!(GraphicsTable::inspect(GraphicsTableRole::NonContext, &bundle).is_err());
    }
}
