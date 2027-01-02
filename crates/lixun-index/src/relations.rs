//! Exact-term lookups on a single live snapshot. Relation keys never enter
//! full-text ranking, hit payloads, or the semantic index.
use super::{LixunIndex, stored_document_by_id, stored_optional_text};
use anyhow::{Result, ensure};
use lixun_core::{RelatedItem, RelationKeys, RelationReason};
use std::collections::{BTreeMap, HashMap, HashSet};
use tantivy::{
    DocAddress, DocSet, Searcher, TantivyDocument, Term,
    schema::{Field, IndexRecordOption, STORED, STRING, SchemaBuilder, Value},
};

const MAX_ITEMS: usize = 24;
const MAX_READS: usize = 128;
const UNAVAILABLE: &str = "Document unavailable in the current index";

/// A source link or byte match on a single index snapshot. No inferred
/// filename families are returned by a confirmed link lookup.
pub struct ConfirmedLink {
    pub anchor: String,
    pub doc_id: String,
    pub reason: RelationReason,
    /// For an indirect link, at least one of these copies must still be available.
    pub via: Vec<String>,
}

#[derive(Default)]
pub struct ConfirmedLinks {
    pub links: Vec<ConfirmedLink>,
    pub truncated: bool,
}

pub enum RelatedResult {
    Items {
        items: Vec<RelatedItem>,
        truncated: bool,
    },
    Comparison {
        left: String,
        right: String,
    },
}

pub(super) struct RelationFields {
    identity: Field,
    parent: Field,
    digest: Field,
    family: Field,
}

impl RelationFields {
    pub(super) fn register(builder: &mut SchemaBuilder) -> Self {
        Self {
            identity: builder.add_text_field("relation_identity", STRING | STORED),
            parent: builder.add_text_field("relation_parent", STRING | STORED),
            digest: builder.add_text_field("relation_digest", STRING | STORED),
            family: builder.add_text_field("relation_family", STRING | STORED),
        }
    }

    pub(super) fn add_relations(&self, doc: &mut TantivyDocument, keys: &RelationKeys) {
        for (field, key) in [
            (self.identity, &keys.identity),
            (self.parent, &keys.parent),
            (self.digest, &keys.digest),
            (self.family, &keys.family),
        ] {
            if let Some(value) = key
                .as_deref()
                .filter(|value| !value.is_empty() && value.len() <= 1024)
            {
                doc.add_text(field, value);
            }
        }
    }

    pub(super) fn relation_keys(&self, doc: &TantivyDocument) -> RelationKeys {
        RelationKeys {
            identity: stored_optional_text(doc, self.identity),
            parent: stored_optional_text(doc, self.parent),
            digest: stored_optional_text(doc, self.digest),
            family: stored_optional_text(doc, self.family),
        }
    }
}

fn text(doc: &TantivyDocument, field: Field) -> &str {
    doc.get_first(field)
        .and_then(|v| v.as_str())
        .unwrap_or_default()
}

fn version_pair(a: &RelationKeys, b: &RelationKeys) -> bool {
    a.family.is_some() && a.family == b.family && (a.digest.is_none() || a.digest != b.digest)
}

impl LixunIndex {
    /// Both ends of a comparison must still be visible revisions of one
    /// family. Recheck even if a client previously received a listing.
    pub fn related(
        &self,
        id: &str,
        other: Option<&str>,
        visible: impl Fn(&str, &str) -> bool,
    ) -> Result<RelatedResult> {
        let s = &self.schema;
        let fields = s.relations.as_ref().ok_or_else(|| {
            anyhow::anyhow!("Related items require the new index. Check the rebuild status.")
        })?;
        let searcher = self.reader.searcher();
        let resolve = |id: &str| -> Result<TantivyDocument> {
            stored_document_by_id(&searcher, s.id, id)?
                .filter(|doc| visible(id, text(doc, s.source_instance)))
                .ok_or_else(|| anyhow::anyhow!(UNAVAILABLE))
        };
        let selected = resolve(id)?;
        let keys = fields.relation_keys(&selected);
        let body = text(&selected, s.body);
        if let Some(other_id) = other {
            let other = resolve(other_id)?;
            ensure!(
                id != other_id && version_pair(&keys, &fields.relation_keys(&other)),
                "Select two possible versions to compare"
            );
            let right = text(&other, s.body);
            ensure!(
                !body.trim().is_empty() && !right.trim().is_empty(),
                "Indexed text is unavailable for one or both documents"
            );
            return Ok(RelatedResult::Comparison {
                left: body.to_owned(),
                right: right.to_owned(),
            });
        }

        let mut lookup = Lookup::new(self, fields, &searcher, &visible, id);
        lookup.has_text = !body.trim().is_empty();
        lookup.confirmed(&keys)?;
        use RelationReason::*;
        lookup.find(fields.family, keys.family.as_deref(), PossibleVersion)?;
        lookup.items.sort_by_key(|item| {
            let rank = match item.reason {
                Parent | Child => 0,
                ExactCopy => 1,
                ParentOfCopy => 2,
                PossibleVersion => 3,
            };
            (rank, std::cmp::Reverse(item.hit.timestamp))
        });
        Ok(RelatedResult::Items {
            items: lookup.items,
            truncated: lookup.truncated,
        })
    }

    /// Share the read budget across the entire group so a large selection
    /// cannot multiply the cost of following a popular digest.
    pub fn confirmed_links(
        &self,
        anchors: &[String],
        visible: impl Fn(&str, &str) -> bool,
    ) -> Result<ConfirmedLinks> {
        let mut result = ConfirmedLinks::default();
        let s = &self.schema;
        let Some(fields) = &s.relations else {
            // An older generation may still be serving lexical requests.
            result.truncated = !anchors.is_empty();
            return Ok(result);
        };
        let searcher = self.reader.searcher();
        let mut reads = 0;
        for id in anchors {
            if reads >= MAX_READS {
                result.truncated = true;
                break;
            }
            reads += 1;
            let Some(doc) = stored_document_by_id(&searcher, s.id, id)? else {
                continue;
            };
            if !visible(id, text(&doc, s.source_instance)) {
                continue;
            }
            let mut lookup = Lookup::new(self, fields, &searcher, &visible, id);
            lookup.reads = reads;
            let mut via = lookup.confirmed(&fields.relation_keys(&doc))?;
            reads = lookup.reads;
            result.truncated |= lookup.truncated;
            result
                .links
                .extend(lookup.items.into_iter().map(|item| ConfirmedLink {
                    anchor: id.clone(),
                    via: via.remove(&item.hit.id.0).unwrap_or_default(),
                    doc_id: item.hit.id.0,
                    reason: item.reason,
                }));
        }
        Ok(result)
    }
}

struct Lookup<'a> {
    index: &'a LixunIndex,
    fields: &'a RelationFields,
    searcher: &'a Searcher,
    visible: &'a dyn Fn(&str, &str) -> bool,
    seen: HashSet<String>,
    parents: BTreeMap<String, Vec<String>>,
    has_text: bool,
    items: Vec<RelatedItem>,
    reads: usize,
    truncated: bool,
}

impl<'a> Lookup<'a> {
    fn new(
        index: &'a LixunIndex,
        fields: &'a RelationFields,
        searcher: &'a Searcher,
        visible: &'a dyn Fn(&str, &str) -> bool,
        id: &str,
    ) -> Self {
        Self {
            index,
            fields,
            searcher,
            visible,
            seen: HashSet::from([id.to_owned()]),
            parents: BTreeMap::new(),
            has_text: false,
            items: Vec::new(),
            reads: 0,
            truncated: false,
        }
    }

    fn confirmed(&mut self, keys: &RelationKeys) -> Result<HashMap<String, Vec<String>>> {
        use RelationReason::*;
        let fields = self.fields;
        self.find(fields.identity, keys.parent.as_deref(), Parent)?;
        self.find(fields.parent, keys.identity.as_deref(), Child)?;
        self.find(fields.digest, keys.digest.as_deref(), ExactCopy)?;
        // Follow just one extra edge, only through visible byte-identical items.
        let mut via = HashMap::new();
        for (key, copies) in std::mem::take(&mut self.parents) {
            let start = self.items.len();
            self.find(fields.identity, Some(&key), ParentOfCopy)?;
            for item in &self.items[start..] {
                via.insert(item.hit.id.0.clone(), copies.clone());
            }
        }
        Ok(via)
    }

    fn find(&mut self, field: Field, value: Option<&str>, reason: RelationReason) -> Result<()> {
        let Some(value) = value else { return Ok(()) };
        if self.truncated {
            return Ok(());
        }
        let term = Term::from_field_text(field, value);
        for (ord, segment) in self.searcher.segment_readers().iter().enumerate() {
            let inv = segment.inverted_index(field)?;
            let Some(mut postings) = inv.read_postings(&term, IndexRecordOption::Basic)? else {
                continue;
            };
            while postings.doc() != tantivy::TERMINATED {
                let num = postings.doc();
                postings.advance();
                if segment.is_deleted(num) {
                    continue;
                }
                if self.reads >= MAX_READS {
                    self.truncated = true;
                    return Ok(());
                }
                self.reads += 1;
                let doc = self.searcher.doc(DocAddress::new(ord as u32, num))?;
                self.consider(&doc, reason);
                if self.truncated {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn consider(&mut self, doc: &TantivyDocument, reason: RelationReason) {
        let s = &self.index.schema;
        let id = text(doc, s.id);
        if !self.seen.insert(id.to_owned()) || !(self.visible)(id, text(doc, s.source_instance)) {
            return;
        }
        if self.items.len() >= MAX_ITEMS {
            self.truncated = true;
            return;
        }
        if reason == RelationReason::ExactCopy
            && let Some(parent) = stored_optional_text(doc, self.fields.parent)
        {
            self.parents.entry(parent).or_default().push(id.to_owned());
        }
        self.items.push(RelatedItem {
            hit: self.index.hit_from_stored(doc, false),
            reason,
            can_compare: reason == RelationReason::PossibleVersion
                && self.has_text
                && !text(doc, s.body).trim().is_empty(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{create_index_with_docs, sample_document};
    use lixun_core::Document;

    fn file(id: &str, name: &str, bytes: &str, text: &str) -> Document {
        let mut doc = sample_document(id, name, text);
        doc.relations.family = RelationKeys::filename_family(name);
        doc.relations.digest = RelationKeys::content_digest(bytes.as_bytes());
        doc
    }

    fn list(index: &LixunIndex, id: &str) -> (Vec<RelatedItem>, bool) {
        let RelatedResult::Items { items, truncated } =
            index.related(id, None, |_, _| true).unwrap()
        else {
            panic!()
        };
        (items, truncated)
    }

    #[test]
    fn matches_original_bytes_before_names_and_never_matches_extracted_text_alone() {
        let docs = [
            file("a", "ref.txt", "bytes", "sample"),
            file("b", "ref (1).txt", "bytes", "sample"),
            file("c", "ref-v2.txt", "different", "sample"),
            file("d", "other.txt", "irrelevant", "sample"),
            file("e", "ref-v3.txt", "scan", ""),
        ];
        let (_tmp, index) = create_index_with_docs(&docs);
        let (items, truncated) = list(&index, "a");
        assert!(!truncated);
        assert_eq!(items.len(), 3);
        assert!(items.iter().all(|item| item.hit.body.is_none()));
        assert_eq!(items[0].reason, RelationReason::ExactCopy);
        assert_eq!(items[0].hit.id.0, "b");
        assert!(!items[0].can_compare);
        for item in &items[1..] {
            assert_eq!(item.reason, RelationReason::PossibleVersion);
            assert_eq!(item.can_compare, item.hit.id.0 == "c");
        }
        let RelatedResult::Comparison { left, right } =
            index.related("a", Some("c"), |_, _| true).unwrap()
        else {
            panic!()
        };
        assert_eq!(left, "sample");
        assert_eq!(right, "sample");
        for id in ["a", "b", "d", "e", "deleted"] {
            assert!(index.related("a", Some(id), |_, _| true).is_err());
        }
        assert!(index.related("a", Some("c"), |id, _| id != "c").is_err());
        assert!(
            index
                .related("a", None, |_, source| source != "test")
                .is_err()
        );
    }

    #[test]
    fn replacing_a_body_preserves_links_and_deleting_a_copy_removes_the_indirect_parent() {
        let a = file("a", "ref.txt", "bytes", "sample");
        let mut b = file("b", "renamed.txt", "bytes", "");
        b.relations.parent = Some("record:42".into());
        let mut c = sample_document("c", "container", "sample");
        c.relations.identity = b.relations.parent.clone();
        let (_tmp, index) = create_index_with_docs(&[a, b.clone(), c]);
        let mut updated = index.get_doc_by_id("b").unwrap().unwrap();
        assert_eq!(updated.relations, b.relations);
        updated.body = Some("recognized".into());
        let mut writer = index.writer(20_000_000).unwrap();
        index.upsert(&updated, &mut writer).unwrap();
        index.commit(&mut writer).unwrap();
        index.reload().unwrap();
        let (items, _) = list(&index, "a");
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].reason, RelationReason::ParentOfCopy);
        assert_eq!(items[1].hit.id.0, "c");
        index.delete_by_id("b", &mut writer).unwrap();
        index.commit(&mut writer).unwrap();
        index.reload().unwrap();
        assert!(list(&index, "a").0.is_empty());
    }

    #[test]
    fn confirmed_group_uses_visible_links_only_and_skips_names() {
        let a = file("a", "ref.txt", "bytes", "sample");
        let mut b = file("b", "renamed.txt", "bytes", "");
        b.relations.parent = Some("record:42".into());
        let mut c = sample_document("c", "container", "sample");
        c.relations.identity = b.relations.parent.clone();
        let d = file("d", "ref-v2.txt", "new", "");
        let (_tmp, index) = create_index_with_docs(&[a, b, c, d]);
        let ids = ["a".to_owned(), "c".to_owned()];
        let result = index.confirmed_links(&ids, |_, _| true).unwrap();
        assert!(!result.truncated);
        assert_eq!(result.links[1].via, ["b"]);
        let edges = result
            .links
            .iter()
            .map(|e| (e.anchor.as_str(), e.doc_id.as_str(), e.reason))
            .collect::<Vec<_>>();
        assert_eq!(
            edges,
            [
                ("a", "b", RelationReason::ExactCopy),
                ("a", "c", RelationReason::ParentOfCopy),
                ("c", "b", RelationReason::Child),
            ]
        );
        for blocked in ["b", "a"] {
            let result = index
                .confirmed_links(&ids[..1], |id, _| id != blocked)
                .unwrap();
            assert!(result.links.is_empty());
        }
    }

    #[test]
    fn caps_output_and_work_even_when_many_hits_are_filtered() {
        let docs: Vec<_> = (0..MAX_READS + 10)
            .map(|n| file(&n.to_string(), "ref.txt", "bytes", ""))
            .collect();
        let (_tmp, index) = create_index_with_docs(&docs);
        let (items, truncated) = list(&index, "0");
        assert_eq!(items.len(), MAX_ITEMS);
        assert!(truncated);
        let RelatedResult::Items { items, truncated } =
            index.related("0", None, |id, _| id == "0").unwrap()
        else {
            panic!()
        };
        assert!(items.is_empty() && truncated);
        let ids = (0..10).map(|n| n.to_string()).collect::<Vec<_>>();
        let result = index.confirmed_links(&ids, |_, _| true).unwrap();
        assert!(result.truncated);
        assert!(!result.links.is_empty() && result.links.len() < MAX_READS);
    }
}
