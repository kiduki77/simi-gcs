//! The lineage vocabulary every ops producer and the lineage reader share (spec REC-26): which
//! kinds of node exist, how each is spelled in a `simi_store::lineage` key, and which edges a
//! producer may record.

use std::num::NonZeroU32;

use crate::sortie::{canonical_device_id, is_sortie_id};

pub const MISSION_REVISION: &str = "mission_revision";
pub const SORTIE: &str = "sortie";

/// One record lineage can name, in its owner's one spelling.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LineageNode {
    MissionRevision(MissionRevision),
    Sortie(Sortie),
}

/// A mission library revision: `mission_revision`, id `<32 lowercase hex>.<revision>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MissionRevision {
    key: String,
    revision: NonZeroU32,
}

impl MissionRevision {
    /// `None` unless `key` is a library key, 32 lowercase hex digits. The library folds no case.
    pub fn new(key: &str, revision: NonZeroU32) -> Option<Self> {
        let library_key =
            key.len() == 32 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        library_key.then(|| Self {
            key: key.to_owned(),
            revision,
        })
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn revision(&self) -> NonZeroU32 {
        self.revision
    }
}

/// A sortie the vehicle named: `sortie`, id `<device_id>.<sortie_id>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Sortie {
    device_id: String,
    sortie_id: String,
}

impl Sortie {
    /// The sortie with its device id folded to the one spelling. `None` when either part names
    /// no archive directory.
    pub fn new(device_id: &str, sortie_id: &str) -> Option<Self> {
        let device_id = canonical_device_id(device_id)?;
        is_sortie_id(sortie_id).then(|| Self {
            device_id,
            sortie_id: sortie_id.to_owned(),
        })
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn sortie_id(&self) -> &str {
        &self.sortie_id
    }
}

impl LineageNode {
    /// The node `kind` and `id` name, folded to the one spelling. `None` when the kind is not in
    /// the vocabulary or the id does not parse. Neither id part may hold a `.`.
    pub fn parse(kind: &str, id: &str) -> Option<LineageNode> {
        let (left, right) = id.split_once('.')?;
        match kind {
            MISSION_REVISION => {
                MissionRevision::new(left, right.parse().ok()?).map(LineageNode::MissionRevision)
            }
            SORTIE => Sortie::new(left, right).map(LineageNode::Sortie),
            _ => None,
        }
    }

    /// `<kind>:<id>`, the `simi_store::lineage` key.
    pub fn key(&self) -> String {
        match self {
            LineageNode::MissionRevision(revision) => {
                format!("{MISSION_REVISION}:{}.{}", revision.key, revision.revision)
            }
            LineageNode::Sortie(sortie) => {
                format!("{SORTIE}:{}.{}", sortie.device_id, sortie.sortie_id)
            }
        }
    }
}

/// How a child was made from its parent. `Reinspects` is recorded by its producer; `Flew` is
/// derived when lineage is read, from the plan a sortie flew, and never recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Relation {
    Reinspects,
    Flew,
}

impl Relation {
    pub fn as_str(self) -> &'static str {
        match self {
            Relation::Reinspects => "reinspects",
            Relation::Flew => "flew",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "reinspects" => Some(Relation::Reinspects),
            "flew" => Some(Relation::Flew),
            _ => None,
        }
    }
}

/// An edge a producer records in the transaction that writes its child. Each relation has its
/// own constructor, so an edge never joins the wrong kinds.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Edge {
    child: LineageNode,
    parent: LineageNode,
    relation: Relation,
}

impl Edge {
    /// `revision` was planned to reinspect what `sortie` captured.
    pub fn reinspects(revision: MissionRevision, sortie: Sortie) -> Edge {
        Edge {
            child: LineageNode::MissionRevision(revision),
            parent: LineageNode::Sortie(sortie),
            relation: Relation::Reinspects,
        }
    }

    pub fn child(&self) -> &LineageNode {
        &self.child
    }

    pub fn parent(&self) -> &LineageNode {
        &self.parent
    }

    pub fn relation(&self) -> Relation {
        self.relation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_round_trip_in_one_spelling() {
        let key = "0123456789abcdef0123456789abcdef";
        for (kind, id, expected) in [
            (MISSION_REVISION, format!("{key}.3"), format!("{key}.3")),
            (MISSION_REVISION, format!("{key}.+3"), format!("{key}.3")),
            (
                SORTIE,
                "DX-0123456789abcdef.3-x".to_owned(),
                "dx-0123456789ABCDEF.3-x".to_owned(),
            ),
        ] {
            let node = LineageNode::parse(kind, &id).unwrap();
            assert_eq!(node.key(), format!("{kind}:{expected}"));
            let (parsed_kind, parsed_id) = node
                .key()
                .split_once(':')
                .map(|(k, i)| (k.to_owned(), i.to_owned()))
                .unwrap();
            assert_eq!(LineageNode::parse(&parsed_kind, &parsed_id), Some(node));
        }
    }

    #[test]
    fn ids_outside_the_vocabulary_do_not_parse() {
        let key = "0123456789abcdef0123456789abcdef";
        for (kind, id) in [
            ("plan", format!("{key}.3")),
            (MISSION_REVISION, format!("{key}.3.1")),
            (MISSION_REVISION, format!("{key}.-3")),
            (MISSION_REVISION, format!("{}.3", &key[1..])),
            (SORTIE, "dx-1.a.b".to_owned()),
            (SORTIE, "dx-1.".to_owned()),
            (SORTIE, ".3-x".to_owned()),
        ] {
            assert_eq!(LineageNode::parse(kind, &id), None, "{kind}/{id}");
        }
    }
}
