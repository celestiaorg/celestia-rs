//! IAVL export/import (the node stream used by Cosmos SDK state-sync
//! snapshots): every node in post-order as `(key, value, version, height)`.
//! Inner nodes carry their separator key and no value.

use std::collections::HashMap;
use std::sync::Arc;

use kvdb::WriteBatch;

use crate::mutate::load;
use crate::node::{
    Inner, Leaf, Link, Node, NodeKey, StoredRef, encode_inner, encode_leaf, encode_root,
};
use crate::nodedb::{NodeDb, db_err};
use crate::{Error, Result, Tree, Version, inner_hash, leaf_hash};

/// One exported node (Go `iavl.ExportNode`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportNode {
    /// Leaf key, or the inner node's separator key.
    pub key: Vec<u8>,
    /// Leaf value; empty for inner nodes.
    pub value: Vec<u8>,
    /// Version the node was created at.
    pub version: Version,
    /// Subtree height (0 for leaves).
    pub height: i8,
}

/// Post-order node iterator over one committed version.
#[derive(Debug)]
pub struct Exporter {
    ndb: Option<Arc<NodeDb>>,
    stack: Vec<(Arc<Node>, bool)>,
}

impl Exporter {
    pub(crate) fn new(ndb: Option<Arc<NodeDb>>, root: Option<&Link>) -> Result<Self> {
        let mut stack = Vec::new();
        if let Some(root) = root {
            stack.push((load(ndb.as_deref(), root)?, false));
        }
        Ok(Self { ndb, stack })
    }
}

impl Iterator for Exporter {
    type Item = Result<ExportNode>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (node, expanded) = self.stack.pop()?;
            if let (Node::Inner(inner), false) = (&*node, expanded) {
                let children = load(self.ndb.as_deref(), &inner.left)
                    .and_then(|l| Ok((l, load(self.ndb.as_deref(), &inner.right)?)));
                let (left, right) = match children {
                    Ok(children) => children,
                    Err(err) => {
                        self.stack.clear();
                        return Some(Err(err));
                    }
                };
                self.stack.push((Arc::clone(&node), true));
                self.stack.push((right, false));
                self.stack.push((left, false));
                continue;
            }
            let Some(version) = node.saved_version() else {
                self.stack.clear();
                return Some(Err(Error::MalformedNode("cannot export an unsaved node")));
            };
            return Some(Ok(match &*node {
                Node::Leaf(leaf) => ExportNode {
                    key: leaf.key.clone(),
                    value: leaf.value.clone(),
                    version,
                    height: 0,
                },
                Node::Inner(inner) => ExportNode {
                    key: inner.key.clone(),
                    value: Vec::new(),
                    version,
                    height: inner.height,
                },
            }));
        }
    }
}

/// Rebuilds a tree at `version` from a post-order [`ExportNode`] stream.
///
/// Storage-backed imports flush node writes to the backend in bounded
/// batches while importing; the root record is only queued by
/// [`Importer::commit`], so an interrupted import never yields a readable
/// version.
#[derive(Debug)]
pub struct Importer {
    ndb: Option<Arc<NodeDb>>,
    version: Version,
    stack: Vec<Subtree>,
    nonces: HashMap<Version, u32>,
    batch: WriteBatch,
}

// Keep authenticated leaf bounds even when the node batch has been flushed.
#[derive(Debug)]
struct Subtree {
    link: Link,
    min: Arc<[u8]>,
    max: Arc<[u8]>,
}

const IMPORT_FLUSH_OPS: usize = 50_000;

// The post-order stack has at most one completed left subtree per
// ancestor plus the current leaf. Each parent has strictly greater i8
// height than its children, so a completed tree can never need more.
const IMPORT_SUBTREES_MAX: usize = i8::MAX as usize + 1;

impl Importer {
    /// Starts an import at `version` into `ndb` (or into memory). The node
    /// store must not hold any version yet.
    pub fn new(ndb: Option<Arc<NodeDb>>, version: Version) -> Result<Self> {
        if version <= 0 {
            return Err(Error::InvalidVersion { version });
        }
        if let Some(ndb) = &ndb
            && !ndb.roots()?.is_empty()
        {
            return Err(Error::InvalidVersion { version });
        }
        Ok(Self {
            ndb,
            version,
            stack: Vec::new(),
            nonces: HashMap::new(),
            batch: WriteBatch::new(),
        })
    }

    fn validate_leaf(&self, key: &[u8]) -> Result<()> {
        if key.is_empty() {
            return Err(Error::EmptyKey);
        }
        if self.stack.len() >= IMPORT_SUBTREES_MAX {
            return Err(Error::MalformedNode("too many pending subtrees"));
        }
        if self
            .stack
            .last()
            .is_some_and(|left| left.max.as_ref() >= key)
        {
            return Err(Error::MalformedNode("unordered leaves"));
        }
        Ok(())
    }

    fn take_children(&mut self, height: i8, key: &[u8]) -> Result<(Subtree, Subtree)> {
        let n = self.stack.len();
        if n < 2
            || self.stack[n - 1].link.height() >= height
            || self.stack[n - 2].link.height() >= height
        {
            return Err(Error::MalformedNode(
                "inner node without two lower children",
            ));
        }
        // A separator may lie in a gap after deletion. Its comparison
        // must still direct every retained leaf to its own subtree.
        if self.stack[n - 2].max.as_ref() >= key || key > self.stack[n - 1].min.as_ref() {
            return Err(Error::MalformedNode("invalid inner separator"));
        }
        let right = self.stack.pop().ok_or(Error::MalformedNode("stack"))?;
        let left = self.stack.pop().ok_or(Error::MalformedNode("stack"))?;
        Ok((left, right))
    }

    /// Adds the next node of the post-order stream.
    pub fn add(&mut self, node: ExportNode) -> Result<()> {
        if node.version > self.version || node.version <= 0 {
            return Err(Error::InvalidVersion {
                version: node.version,
            });
        }
        let version = node.version;
        let (bytes, saved, height, size, hash, min, max) = if node.height == 0 {
            self.validate_leaf(&node.key)?;
            let key: Arc<[u8]> = Arc::from(node.key.as_slice());
            let hash = leaf_hash(version, &node.key, &node.value);
            let bytes = self
                .ndb
                .as_ref()
                .map(|_| encode_leaf(&node.key, &node.value));
            let saved = Node::Leaf(Leaf {
                touched: crate::node::Touch::default(),
                key: node.key,
                value: node.value,
                version,
                hash: Some(hash),
            });
            (bytes, saved, 0, 1, hash, Arc::clone(&key), key)
        } else {
            if !node.value.is_empty() {
                return Err(Error::MalformedNode("unexpected inner value"));
            }
            let (left_tree, right_tree) = self.take_children(node.height, &node.key)?;
            let Subtree {
                link: left, min, ..
            } = left_tree;
            let Subtree {
                link: right, max, ..
            } = right_tree;
            let size = left.size() + right.size();
            let hash = inner_hash(
                i64::from(node.height),
                size,
                version,
                left.hash_for(version),
                right.hash_for(version),
            );
            let bytes = match (&left, &right) {
                (Link::Stored(l, _), Link::Stored(r, _)) => Some(encode_inner(
                    &node.key,
                    node.height,
                    size,
                    &hash,
                    l.nk,
                    r.nk,
                )),
                _ => None,
            };
            let saved = Node::Inner(Inner {
                touched: crate::node::Touch::default(),
                key: node.key,
                height: node.height,
                size,
                left,
                right,
                version,
                hash: Some(hash),
            });
            (bytes, saved, node.height, size, hash, min, max)
        };
        let link = match (&self.ndb, bytes) {
            (Some(ndb), Some(bytes)) => {
                let nonce = self.nonces.entry(version).or_insert(0);
                *nonce += 1;
                let r = StoredRef {
                    nk: NodeKey {
                        version,
                        nonce: *nonce,
                    },
                    hash,
                    height,
                    size,
                };
                ndb.put_node(&mut self.batch, r.nk, bytes, Arc::new(saved));
                if self.batch.len() >= IMPORT_FLUSH_OPS {
                    ndb.backend()
                        .write(std::mem::take(&mut self.batch))
                        .map_err(db_err)?;
                }
                Link::stored(r)
            }
            (None, None) => Link::mem(saved),
            _ => return Err(Error::Corrupt("mixed import links")),
        };
        self.stack.push(Subtree { link, min, max });
        Ok(())
    }

    /// Finishes the import: queues the remaining nodes and the root record
    /// into `batch` (which the caller must write) and returns the tree.
    pub fn commit(mut self, batch: &mut WriteBatch) -> Result<Tree> {
        if self.stack.len() > 1 {
            return Err(Error::MalformedNode("import stream left several roots"));
        }
        let root = self.stack.pop().map(|tree| tree.link);
        if let Some(ndb) = &self.ndb {
            let root_ref = match &root {
                Some(Link::Stored(r, _)) => Some(*r),
                Some(Link::Mem(_)) => return Err(Error::Corrupt("mixed import links")),
                None => None,
            };
            batch.extend(std::mem::take(&mut self.batch));
            batch.put(ndb.root_key(self.version), encode_root(root_ref.as_ref()));
        }
        Ok(Tree::from_import(self.ndb, self.version, root))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(key: u8, height: i8) -> ExportNode {
        ExportNode {
            key: vec![key],
            height,
            version: 1,
            value: Vec::new(),
        }
    }

    // A gap and the right minimum route correctly. Neither outside boundary does.
    #[test]
    fn import_checks_separator_against_leaf_bounds() -> Result<()> {
        for separator in [2, 3, 4, 5] {
            let mut importer = Importer::new(None, 1)?;
            for item in [node(1, 0), node(2, 0), node(2, 1), node(4, 0)] {
                importer.add(item)?;
            }
            let result = importer.add(node(separator, 2));
            if matches!(separator, 3 | 4) {
                result?;
            } else {
                assert!(matches!(result, Err(Error::MalformedNode(_))));
            }
        }
        Ok(())
    }

    // The SDK export format carries values only on leaves. An inner
    // node's value would be discarded without entering the restored tree.
    #[test]
    fn import_rejects_inner_values_before_consuming_the_children() -> Result<()> {
        let mut importer = Importer::new(None, 1)?;
        importer.add(node(1, 0))?;
        importer.add(node(2, 0))?;
        let mut inner = node(2, 1);
        inner.value.push(1);
        assert!(matches!(importer.add(inner), Err(Error::MalformedNode(_))));
        importer.add(node(2, 1))?;
        assert_eq!(importer.stack.len(), 1);
        Ok(())
    }

    // The deepest representable right spine fits exactly. One further
    // leaf could never be combined with the others into a single root.
    #[test]
    fn import_limits_pending_subtrees_to_the_height_range() -> Result<()> {
        let mut importer = Importer::new(None, 1)?;
        for key in 1..=128 {
            importer.add(node(key, 0))?;
        }
        assert!(matches!(
            importer.add(node(129, 0)),
            Err(Error::MalformedNode(_))
        ));
        for (height, key) in (1..=i8::MAX).zip((2..=128).rev()) {
            importer.add(node(key, height))?;
        }
        assert_eq!(importer.stack.len(), 1);
        Ok(())
    }

    // Leaf order is strict across adjacent subtrees, including duplicate keys.
    #[test]
    fn import_requires_increasing_leaves() -> Result<()> {
        for key in [1, 2] {
            let mut importer = Importer::new(None, 1)?;
            importer.add(node(2, 0))?;
            assert!(matches!(
                importer.add(node(key, 0)),
                Err(Error::MalformedNode(_))
            ));
        }
        Ok(())
    }
}
