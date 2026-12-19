//! The lineage vocabulary every ops producer and the lineage reader share (spec REC-26): which
//! kinds of node exist and how each is spelled in a `simi_store::lineage` key.

use std::num::NonZeroU32;

/// One record lineage can name, in its owner's one spelling.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LineageNode {
    /// A mission library revision: `mission_revision`, id `<32 lowercase hex>.<revision>`.
    MissionRevision { key: String, revision: NonZeroU32 },
    /// A sortie the vehicle named: `sortie`, id `<device_id>.<sortie_id>`.
    Sortie {
        device_id: String,
        sortie_id: String,
    },
}

impl LineageNode {
    /// The node `kind` and `id` name, folded to the one spelling. `None` when the kind is not in
    /// the vocabulary or the id does not parse.
    pub fn parse(_kind: &str, _id: &str) -> Option<LineageNode> {
        todo!("G6-12: LineageNode::parse")
    }

    /// `<kind>:<id>`, the `simi_store::lineage` key.
    pub fn key(&self) -> String {
        todo!("G6-12: LineageNode::key")
    }
}
