//! The coverage checker over the raw table, spec and claim text.

#![allow(dead_code)]

pub struct Inputs<'a> {
    pub table: &'a str,
    pub spec_index: &'a str,
    /// `(file name, text)` of each `docs/spec/parts` file.
    pub spec_parts: &'a [(&'a str, &'a str)],
    /// `simi-gcs error-situations` stdout.
    pub claims: &'a str,
    pub dispositions: &'a [Disposition],
}

#[derive(Debug, PartialEq)]
pub enum Problem {
    Uncovered {
        situation_id: String,
        area: String,
        source: String,
    },
    UnknownClaim {
        type_name: String,
        situation_id: String,
    },
    DuplicateClaim {
        type_name: String,
        situation_id: String,
    },
    ClaimedAndDisposed {
        situation_id: String,
    },
    WrongFeatureKind {
        feature: String,
        why: WhyKind,
    },
    UnknownFeature {
        feature: String,
    },
    QuoteNotFound {
        feature: String,
        quote: String,
    },
    StaleDisposition {
        key: String,
    },
    DisposedTwice {
        situation_id: String,
    },
    BadInput {
        what: String,
    },
}

#[derive(Debug, PartialEq)]
pub enum WhyKind {
    Studio,
    Retired,
    RemovedBySpec,
}

pub struct Disposition {
    pub key: Key,
    pub why: Why,
}

pub enum Key {
    /// `source` before `:line`, covering every row of that old file.
    File(&'static str),
    Situation(&'static str),
}

pub enum Why {
    Studio(&'static str),
    Retired(&'static str),
    RemovedBySpec {
        feature: &'static str,
        quote: &'static str,
    },
}

pub fn check(_inputs: &Inputs) -> Vec<Problem> {
    todo!("G8-10 checker")
}
