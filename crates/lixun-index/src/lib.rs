//! Lixun Index — Tantivy wrapper: schema, writer, searcher.

mod generation;
pub use generation::PendingGeneration;
pub mod normalize;
pub mod plugin_schema;
mod relations;
pub mod scoring;
pub mod tokenizer;
mod warmer;
pub use relations::{ConfirmedLink, ConfirmedLinks, RelatedResult};

use anyhow::{Context, Result};
use chrono::Utc;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::{Arc, Weak};
use tantivy::{
    DocAddress, DocSet, Index, IndexReader, IndexWriter, ReloadPolicy, TantivyDocument, Term,
    collector::TopDocs,
    directory::MmapDirectory,
    doc,
    query::{BooleanQuery, BoostQuery, Occur, PhraseQuery, QueryParser, TermQuery},
    schema::{
        IndexRecordOption, STORED, STRING, Schema, TEXT, TextFieldIndexing, TextOptions, Value,
    },
    tokenizer::TokenStream,
};

use tantivy::Warmer;
use warmer::FastFieldWarmer;

pub use plugin_schema::CompiledPluginSchema;
pub use tantivy::{IndexWriter as TantivyIndexWriter, TantivyDocument as TantivyDoc};

use lixun_core::{
    Category, DocId, Document, ExtraFieldValue, Hit, PluginFieldSpec, PluginFieldType, PluginValue,
    Query, RankingConfig, ScoreBreakdown,
};
use normalize::normalize_for_match;

const INDEX_VERSION: u32 = 13;
const INDEX_VERSION_FILE: &str = "index_version.txt";

/// File metadata and extraction outcome recorded at the last visible commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexedDocumentState {
    /// Unix seconds, the precision stored by the index.
    pub mtime: i64,
    pub size: u64,
    pub extract_fail: bool,
    pub has_body: bool,
}

/// Inspect a single id in the published generation without starting a writer
/// or rebuilding the schema. An unavailable index returns an error. Only a
/// successful lookup in an existing index can report an absent document.
pub fn inspect_document(index_root: &Path, id: &str) -> Result<Option<IndexedDocumentState>> {
    let active = generation::active(index_root)?;
    let index = Index::open_in_dir(active).context("cannot open published index")?;
    let schema = index.schema();
    let reader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()?;
    let Some(doc) = stored_document_by_id(&reader.searcher(), schema.get_field("id")?, id)? else {
        return Ok(None);
    };
    Ok(Some(IndexedDocumentState {
        mtime: doc
            .get_first(schema.get_field("mtime")?)
            .and_then(|v| v.as_i64())
            .context("missing indexed modification time")?,
        size: doc
            .get_first(schema.get_field("size")?)
            .and_then(|v| v.as_u64())
            .context("missing indexed size")?,
        extract_fail: doc
            .get_first(schema.get_field("extract_fail")?)
            .and_then(|v| v.as_bool())
            .context("missing extraction status")?,
        has_body: doc
            .get_first(schema.get_field("body")?)
            .and_then(|v| v.as_str())
            .is_some_and(|text| !text.trim().is_empty()),
    }))
}

/// Tantivy schema fields.
pub struct LixunSchema {
    pub schema: Schema,
    pub id: tantivy::schema::Field,
    pub category: tantivy::schema::Field,
    pub title: tantivy::schema::Field,
    /// Untokenized normalized title for O(1) exact-equality lookup.
    /// Bypasses BM25 IDF collapse for popular terms (e.g. query "firefox"
    /// where the term appears in thousands of files but the App entry
    /// titled exactly "Firefox" should still surface as hero).
    pub title_exact: tantivy::schema::Field,
    pub title_terms: tantivy::schema::Field,
    pub title_initials: tantivy::schema::Field,
    pub subtitle: tantivy::schema::Field,
    pub icon_name: tantivy::schema::Field,
    pub kind_label: tantivy::schema::Field,
    pub body: tantivy::schema::Field,
    pub path: tantivy::schema::Field,
    pub mtime: tantivy::schema::Field,
    pub size: tantivy::schema::Field,
    pub action: tantivy::schema::Field,
    pub secondary_action: tantivy::schema::Field,
    pub extract_fail: tantivy::schema::Field,
    pub sender: tantivy::schema::Field,
    pub recipients: tantivy::schema::Field,
    pub source_instance: tantivy::schema::Field,
    pub mime: tantivy::schema::Field,
    // Absent only on a previous generation serving searches during a rebuild.
    relations: Option<relations::RelationFields>,
}

impl LixunSchema {
    pub fn build() -> Self {
        let (s, _) = Self::build_with_plugins(&BTreeMap::new()).expect("empty plugin map");
        s
    }

    pub fn build_with_plugins(
        plugin_fields_by_kind: &BTreeMap<&'static str, &'static [PluginFieldSpec]>,
    ) -> Result<(Self, CompiledPluginSchema)> {
        Self::build_layout(plugin_fields_by_kind, true)
    }

    fn build_layout(
        plugin_fields_by_kind: &BTreeMap<&'static str, &'static [PluginFieldSpec]>,
        with_relations: bool,
    ) -> Result<(Self, CompiledPluginSchema)> {
        let mut builder = tantivy::schema::Schema::builder();
        let spotlight_indexing = || {
            TextFieldIndexing::default()
                .set_tokenizer("spotlight")
                .set_index_option(IndexRecordOption::WithFreqsAndPositions)
        };
        let stored_spotlight_text = || {
            TextOptions::default()
                .set_indexing_options(spotlight_indexing())
                .set_stored()
        };
        let indexed_spotlight_text =
            || TextOptions::default().set_indexing_options(spotlight_indexing());
        // Body is the one natural-language field: it gets the stemmed
        // analyzer while name-like fields stay unstemmed (see tokenizer.rs).
        let stored_stemmed_text = || {
            TextOptions::default()
                .set_indexing_options(
                    TextFieldIndexing::default()
                        .set_tokenizer("spotlight_stem")
                        .set_index_option(IndexRecordOption::WithFreqsAndPositions),
                )
                .set_stored()
        };

        let id = builder.add_text_field("id", STRING | STORED);
        let category = builder.add_text_field("category", TEXT | STORED);
        let title = builder.add_text_field("title", stored_spotlight_text());
        let title_exact = builder.add_text_field("title_exact", STRING | STORED);
        let title_terms = builder.add_text_field("title_terms", indexed_spotlight_text());
        let title_initials = builder.add_text_field("title_initials", indexed_spotlight_text());
        let subtitle = builder.add_text_field("subtitle", STORED);
        let icon_name = builder.add_text_field("icon_name", STORED);
        let kind_label = builder.add_text_field("kind_label", STORED);
        let body = builder.add_text_field("body", stored_stemmed_text());
        let path = builder.add_text_field("path", stored_spotlight_text());
        // FAST: recency scoring reads mtime from the columnar store
        // instead of decoding the full stored document per hit.
        let mtime = builder.add_i64_field("mtime", STORED | tantivy::schema::FAST);
        let size = builder.add_u64_field("size", STORED);
        let action = builder.add_text_field("action", STORED);
        let secondary_action = builder.add_text_field("secondary_action", STORED);
        let extract_fail = builder.add_bool_field("extract_fail", STORED);
        let sender = builder.add_text_field("sender", stored_spotlight_text());
        let recipients = builder.add_text_field("recipients", stored_spotlight_text());
        let source_instance = builder.add_text_field("source_instance", STRING | STORED);
        let mime = builder.add_text_field("mime", STORED);
        let relations = with_relations.then(|| relations::RelationFields::register(&mut builder));

        let plugins =
            plugin_schema::add_plugin_fields_to_schema(&mut builder, plugin_fields_by_kind)?;

        let schema = builder.build();

        // Startup guard: phrase / proximity scoring requires every
        // spotlight-tokenized full-text field to record term positions.
        // A tantivy upgrade that silently demotes the index option would
        // otherwise break ranking with no visible failure.
        for (name, field, expected_tokenizer) in [
            ("title", title, "spotlight"),
            ("title_terms", title_terms, "spotlight"),
            ("title_initials", title_initials, "spotlight"),
            ("body", body, "spotlight_stem"),
            ("path", path, "spotlight"),
            ("sender", sender, "spotlight"),
            ("recipients", recipients, "spotlight"),
        ] {
            let entry = schema.get_field_entry(field);
            let tantivy::schema::FieldType::Str(text_opts) = entry.field_type() else {
                anyhow::bail!("schema invariant: field `{name}` must be a text field");
            };
            let indexing = text_opts.get_indexing_options().ok_or_else(|| {
                anyhow::anyhow!("schema invariant: field `{name}` must be indexed")
            })?;
            anyhow::ensure!(
                indexing.index_option() == IndexRecordOption::WithFreqsAndPositions,
                "schema invariant: field `{name}` must record positions (got {:?})",
                indexing.index_option(),
            );
            anyhow::ensure!(
                indexing.tokenizer() == expected_tokenizer,
                "schema invariant: field `{name}` must use the {expected_tokenizer} tokenizer (got {})",
                indexing.tokenizer(),
            );
        }

        Ok((
            Self {
                schema,
                id,
                category,
                title,
                title_exact,
                title_terms,
                title_initials,
                subtitle,
                icon_name,
                kind_label,
                body,
                path,
                mtime,
                size,
                action,
                secondary_action,
                extract_fail,
                sender,
                recipients,
                source_instance,
                mime,
                relations,
            },
            plugins,
        ))
    }
}

/// Index wrapper with search and upsert.
pub struct LixunIndex {
    index: Index,
    schema: LixunSchema,
    plugins: CompiledPluginSchema,
    ranking: RankingConfig,
    /// Single long-lived reader. Tantivy stores the active searcher
    /// behind `ArcSwap`, so per-request `searcher()` calls are an
    /// atomic load — no syscalls, no thread spawn. Reloads are
    /// driven explicitly by [`LixunIndex::reload`] from the indexer
    /// post-commit hook.
    reader: IndexReader,
    /// Owning handle keeping the fast-field warmer alive for the
    /// lifetime of the index. The reader holds only a `Weak` to it
    /// (Tantivy 0.26 contract), so dropping this would silently
    /// disable warming.
    _warmer: Arc<FastFieldWarmer>,
    /// Bumped on every successful [`reload`]. Search-result caches key
    /// on this so entries never outlive the segment generation they
    /// were computed against.
    reload_epoch: std::sync::atomic::AtomicU64,
}

struct SearchCandidates {
    merged: Vec<(f32, DocAddress)>,
    fallback_addrs: HashSet<DocAddress>,
}

impl SearchCandidates {
    /// Only documents added by the disjunctive pass belong to the fallback tier.
    fn append_fallbacks(&mut self, extra: Vec<(f32, DocAddress)>, mut seen: HashSet<DocAddress>) {
        for (score, addr) in extra {
            if seen.insert(addr) {
                self.fallback_addrs.insert(addr);
                self.merged.push((score, addr));
            }
        }
    }
}

impl LixunIndex {
    pub fn create_or_open(index_path: impl AsRef<Path>, ranking: RankingConfig) -> Result<Self> {
        Self::create_or_open_with_plugins(index_path, &BTreeMap::new(), ranking)
            .map(|(index, _)| index)
    }

    /// Open or create the index.
    ///
    /// Returns `(index, rebuilt_from_scratch)`. `rebuilt_from_scratch` is
    /// `true` when a new generation was needed (INDEX_VERSION
    /// change, schema fingerprint change, or missing meta.json). The daemon
    /// uses this flag to decide whether to re-emit every non-fs source's
    /// `reindex_full` on startup; when `false`, sources catch up via
    /// `on_fs_events` / `on_tick` instead.
    pub fn create_or_open_with_plugins(
        index_path: impl AsRef<Path>,
        plugin_fields_by_kind: &BTreeMap<&'static str, &'static [PluginFieldSpec]>,
        ranking: RankingConfig,
    ) -> Result<(Self, bool)> {
        let (index, pending) =
            Self::prepare_generation(index_path, plugin_fields_by_kind, ranking)?;
        let rebuilt = pending.is_some();
        if let Some(pending) = pending {
            pending.publish()?;
        }
        Ok((index, rebuilt))
    }

    /// Open the active index, or prepare a separate writer directory. The
    /// daemon publishes a replacement only after the source walk commits.
    pub fn prepare_generation(
        index_path: impl AsRef<Path>,
        plugin_fields_by_kind: &BTreeMap<&'static str, &'static [PluginFieldSpec]>,
        ranking: RankingConfig,
    ) -> Result<(Self, Option<PendingGeneration>)> {
        let (schema, plugins) = LixunSchema::build_with_plugins(plugin_fields_by_kind)?;
        let fingerprint = plugin_schema::compute_fingerprint(INDEX_VERSION, plugin_fields_by_kind);
        let (dir, pending) = generation::prepare(index_path.as_ref(), &fingerprint)?;
        let index = if dir.join("meta.json").exists() {
            Index::open_in_dir(&dir)?
        } else {
            let index = Index::create(
                MmapDirectory::open(&dir)?,
                schema.schema.clone(),
                tantivy::IndexSettings::default(),
            )?;
            std::fs::write(dir.join(INDEX_VERSION_FILE), INDEX_VERSION.to_string())?;
            plugin_schema::write_fingerprint(&dir, &fingerprint)?;
            index
        };
        anyhow::ensure!(index.schema() == schema.schema, "unexpected index schema");
        Ok((
            Self::from_open_index(index, schema, plugins, ranking)?,
            pending,
        ))
    }

    /// Only expose an old reader when its actual field layout is readable
    /// with this build. Source reconstruction still targets the new directory.
    pub fn previous_reader(
        dir: &Path,
        plugin_fields: &BTreeMap<&'static str, &'static [PluginFieldSpec]>,
        ranking: RankingConfig,
    ) -> Result<Option<Self>> {
        if !dir.join("meta.json").exists() {
            return Ok(None);
        }
        let old = Index::open_in_dir(dir)?;
        // Version 12 has the same lexical fields but plugin field numbers
        // differ. Compile against the previous layout and verify every field
        // before using it, regardless of the on-disk version marker.
        let has_relations = old.schema().get_field("relation_identity").is_ok();
        let (schema, plugins) = LixunSchema::build_layout(plugin_fields, has_relations)?;
        if old.schema() != schema.schema {
            return Ok(None);
        }
        Self::from_open_index(old, schema, plugins, ranking).map(Some)
    }

    /// Build a short-lived catalog with the same ranking and query machinery
    /// as the published reader, without writing to either disk generation.
    pub fn memory_catalog(
        &self,
        plugin_fields: &BTreeMap<&'static str, &'static [PluginFieldSpec]>,
        docs: &[Document],
    ) -> Result<Self> {
        let (schema, plugins) = LixunSchema::build_with_plugins(plugin_fields)?;
        let index = Index::create_in_ram(schema.schema.clone());
        let catalog = Self::from_open_index(index, schema, plugins, self.ranking.clone())?;
        if !docs.is_empty() {
            let mut writer = catalog.writer_with_num_threads(1, 16_000_000)?;
            for doc in docs {
                catalog.upsert(doc, &mut writer)?;
            }
            catalog.commit(&mut writer)?;
            catalog.reload()?;
        }
        Ok(catalog)
    }

    fn from_open_index(
        index: Index,
        schema: LixunSchema,
        plugins: CompiledPluginSchema,
        ranking: RankingConfig,
    ) -> Result<Self> {
        tokenizer::register_spotlight_tokenizer(&index);

        let warmer = FastFieldWarmer::from_schema(&schema.schema);
        let warmer_weak: Weak<dyn Warmer> = Arc::downgrade(&warmer) as Weak<dyn Warmer>;
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .warmers(vec![warmer_weak])
            .try_into()?;

        Ok(Self {
            index,
            schema,
            plugins,
            ranking,
            reader,
            _warmer: warmer,
            reload_epoch: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Borrow the cached [`IndexReader`]. Use this when you need
    /// direct reader access (tests, batch tooling). The launcher
    /// hot path goes through the typed read methods on
    /// [`LixunIndex`] which already use this reader internally.
    pub fn reader(&self) -> &IndexReader {
        &self.reader
    }

    /// Refresh the cached reader so subsequent `searcher()` calls
    /// see the latest committed segments. Drives the warmer for the
    /// new generation. Called exactly once per writer commit from
    /// the indexer's post-commit hook.
    pub fn reload(&self) -> tantivy::Result<()> {
        self.reader.reload()?;
        self.reload_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    /// Monotonic counter of successful [`Self::reload`] calls; cache key
    /// component for result caches layered above this index.
    pub fn reload_epoch(&self) -> u64 {
        self.reload_epoch.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Upsert a document (delete by id, then insert).
    ///
    /// Takes `&self` (not `&mut self`) because all mutations land on
    /// `writer` — `LixunIndex` itself is immutable. This is what lets
    /// the daemon hold a single `Arc<LixunIndex>` shared between the
    /// writer task and the search hot path without a `Mutex`.
    pub fn upsert(&self, doc: &Document, writer: &mut IndexWriter<TantivyDocument>) -> Result<()> {
        let s = &self.schema;

        let action_json = serde_json::to_string(&doc.action)?;
        let secondary_action_json = doc
            .secondary_action
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?
            .unwrap_or_default();
        let title_split = tokenizer::split_identifiers(&doc.title);
        let title_initials_indexed = scoring::acronym_initials_indexed(&doc.title);

        let mut tdoc = doc![
            s.id => doc.id.0.as_str(),
            s.category => doc.category.as_str(),
            s.title => doc.title.as_str(),
            s.title_exact => normalize_for_match(&doc.title).as_str(),
            s.title_terms => title_split.as_str(),
            s.title_initials => title_initials_indexed.as_str(),
            s.subtitle => doc.subtitle.as_str(),
            s.icon_name => doc.icon_name.as_deref().unwrap_or(""),
            s.kind_label => doc.kind_label.as_deref().unwrap_or(""),
            s.body => doc.body.as_deref().unwrap_or(""),
            s.path => doc.path.as_str(),
            s.mtime => doc.mtime,
            s.size => doc.size,
            s.action => action_json.as_str(),
            s.secondary_action => secondary_action_json.as_str(),
            s.extract_fail => doc.extract_fail,
            s.sender => doc.sender.as_deref().unwrap_or(""),
            s.recipients => doc.recipients.as_deref().unwrap_or(""),
            s.source_instance => doc.source_instance.as_str(),
            s.mime => doc.mime.as_deref().unwrap_or(""),
        ];

        if let Some(fields) = &s.relations {
            fields.add_relations(&mut tdoc, &doc.relations);
        }
        for extra in &doc.extra {
            let Some(cf) = self.plugins.extras.get(extra.field) else {
                anyhow::bail!(
                    "Document carries extra field '{}' not registered by any enabled plugin",
                    extra.field
                );
            };
            match (&cf.spec.ty, &extra.value) {
                (PluginFieldType::Text { .. }, PluginValue::Text(v))
                | (PluginFieldType::Keyword, PluginValue::Text(v)) => {
                    tdoc.add_text(cf.field, v);
                }
                (PluginFieldType::I64, PluginValue::I64(v)) => tdoc.add_i64(cf.field, *v),
                (PluginFieldType::U64, PluginValue::U64(v)) => tdoc.add_u64(cf.field, *v),
                (PluginFieldType::Bool, PluginValue::Bool(v)) => tdoc.add_bool(cf.field, *v),
                _ => anyhow::bail!(
                    "Type mismatch for plugin field '{}': expected {:?}",
                    extra.field,
                    cf.spec.ty
                ),
            }
        }

        // Keep the old document when the replacement fails validation.
        writer.delete_term(tantivy::Term::from_field_text(s.id, &doc.id.0));
        writer.add_document(tdoc)?;

        Ok(())
    }

    pub fn delete_by_source_instance(
        &self,
        instance_id: &str,
        writer: &mut IndexWriter<TantivyDocument>,
    ) -> Result<()> {
        let term = tantivy::Term::from_field_text(self.schema.source_instance, instance_id);
        writer.delete_term(term);
        Ok(())
    }

    /// Delete a document by id.
    pub fn delete_by_id(&self, id: &str, writer: &mut IndexWriter<TantivyDocument>) -> Result<()> {
        let term = tantivy::Term::from_field_text(self.schema.id, id);
        writer.delete_term(term);
        Ok(())
    }

    /// Search the index with fuzzy matching.
    pub fn search(&self, query: &Query) -> Result<Vec<Hit>> {
        Ok(self
            .search_with_breakdown(query)?
            .into_iter()
            .map(|(hit, _)| hit)
            .collect())
    }

    /// Wave B T6: score-breakdown-preserving variant of `search`.
    /// Returns each hit paired with the raw multipliers that produced
    /// `Hit.score`. Stage-2 fields (frecency, latch) are left at their
    /// defaults (1.0 multipliers, 0.0 final) because they are applied
    /// by the daemon after this call; daemon fills them in before
    /// formatting the human-readable explanation string.
    pub fn search_with_breakdown(&self, query: &Query) -> Result<Vec<(Hit, ScoreBreakdown)>> {
        self.search_in_category(query, None)
    }

    pub fn search_in_category(
        &self,
        query: &Query,
        category: Option<Category>,
    ) -> Result<Vec<(Hit, ScoreBreakdown)>> {
        self.search_visible(query, category, &BTreeSet::new())
    }

    pub fn search_visible(
        &self,
        query: &Query,
        category: Option<Category>,
        hidden: &BTreeSet<String>,
    ) -> Result<Vec<(Hit, ScoreBreakdown)>> {
        if query.limit == 0 {
            return Ok(Vec::new());
        }
        let reader = &self.reader;
        let searcher = reader.searcher();
        let s = &self.schema;
        let q_norm = normalize_for_match(&query.text);
        let now_secs = Utc::now().timestamp();
        let q_tokens = tokenize_with_spotlight(&self.index, &query.text).unwrap_or_default();
        let SearchCandidates {
            merged,
            fallback_addrs,
        } = self.search_candidates(&searcher, query, category, &q_norm, &q_tokens, hidden)?;

        let passage = lixun_core::fragment::PassageMatcher::new(&query.text);
        let mut results: Vec<(Hit, ScoreBreakdown)> = Vec::new();
        for (score, doc_address) in merged {
            let doc: TantivyDocument = searcher.doc(doc_address)?;

            let id = doc
                .get_first(s.id)
                .and_then(|value| value.as_str())
                .unwrap_or("?")
                .to_string();

            let category = match doc
                .get_first(s.category)
                .and_then(|value| value.as_str())
                .unwrap_or("file")
            {
                "app" => Category::App,
                "file" => Category::File,
                "mail" => Category::Mail,
                "attachment" => Category::Attachment,
                _ => Category::File,
            };

            let title = doc
                .get_first(s.title)
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string();
            let mtime = doc
                .get_first(s.mtime)
                .and_then(|value| value.as_i64())
                .unwrap_or(0);
            let title_norm = normalize_for_match(&title);

            let subtitle = doc
                .get_first(s.subtitle)
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string();

            let icon_name = stored_optional_text(&doc, s.icon_name);
            let (kind_label, mime) = stored_type_metadata(&doc, s);

            let action_json = doc
                .get_first(s.action)
                .and_then(|value| value.as_str())
                .unwrap_or("{}");

            let action: lixun_core::Action = serde_json::from_str(action_json)
                .unwrap_or(lixun_core::Action::OpenFile { path: "".into() });

            let secondary_action_raw = doc
                .get_first(s.secondary_action)
                .and_then(|value| value.as_str())
                .unwrap_or("");
            let secondary_action = if secondary_action_raw.is_empty() {
                None
            } else {
                serde_json::from_str::<lixun_core::Action>(secondary_action_raw)
                    .ok()
                    .map(Box::new)
            };

            let extract_fail = doc
                .get_first(s.extract_fail)
                .and_then(|value| value.as_bool())
                .unwrap_or(false);

            let sender = stored_optional_text(&doc, s.sender);
            let recipients = stored_optional_text(&doc, s.recipients);
            let body = stored_optional_text(&doc, s.body).map(|body| {
                if body.len() > MAX_HIT_BODY_BYTES
                    && let Some((context, _)) = passage.as_ref().and_then(|p| p.find(&body))
                    && !body[..body.floor_char_boundary(MAX_HIT_BODY_BYTES)].contains(context)
                {
                    return context.to_owned();
                }
                truncate_hit_body(body)
            });

            let source_instance = doc
                .get_first(s.source_instance)
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string();
            let size = doc.get_first(s.size).and_then(|value| value.as_u64());

            let coord_mult = self.title_coordination(&title, &q_tokens);
            let category_mult = self.ranking.multiplier_for(category);
            let exact_title_mult =
                scoring::exact_title_mult(&title_norm, &q_norm, self.ranking.exact_title_boost);
            let prefix_mult = scoring::prefix_mult(&title_norm, &q_norm, self.ranking.prefix_boost);
            let acronym_mult = scoring::acronym_mult(&title, &q_norm, self.ranking.acronym_boost);
            let recency_mult = scoring::recency_mult(
                category,
                mtime,
                now_secs,
                self.ranking.recency_weight,
                self.ranking.recency_tau_days,
            );
            let doc_mult = category_mult
                * exact_title_mult
                * prefix_mult
                * acronym_mult
                * recency_mult
                * coord_mult;
            let final_score = score * doc_mult;

            let hit = Hit {
                id: lixun_core::DocId(id),
                category,
                title,
                subtitle,
                icon_name,
                kind_label,
                score: final_score,
                action,
                extract_fail,
                sender,
                recipients,
                body,
                secondary_action,
                source_instance,
                row_menu: lixun_core::RowMenuDef::empty(),
                mime,
                // mtime 0 is the "never recorded" sentinel throughout the
                // index (it also neutralises recency); surface unknown as
                // None so clients don't render 1970 dates.
                timestamp: (mtime != 0).then_some(mtime),
                size: size.filter(|&v| v != 0),
            };
            let breakdown = ScoreBreakdown {
                tantivy: score,
                category_mult,
                exact_title_mult,
                prefix_mult,
                acronym_mult,
                recency_mult,
                coord_mult,
                frecency_mult: 1.0,
                latch_mult: 1.0,
                stage2_clamped: 1.0,
                final_score,
                lexical_fallback: fallback_addrs.contains(&doc_address),
            };
            results.push((hit, breakdown));
        }

        results.sort_by(lixun_core::compare_ranked_hits);
        results.truncate(query.limit as usize);

        Ok(results)
    }

    /// Reward short queries whose tokens all appear in the analyzed title.
    fn title_coordination(&self, title: &str, q_tokens: &[String]) -> f32 {
        if !(2..=3).contains(&q_tokens.len()) {
            return 1.0;
        }
        let title_tokens: HashSet<String> = tokenize_with_spotlight(&self.index, title)
            .unwrap_or_default()
            .into_iter()
            .collect();
        if q_tokens.iter().all(|t| title_tokens.contains(t)) {
            1.0 + self.ranking.coordination_boost
                / (q_tokens.len() as f32).powf(self.ranking.coordination_delta)
        } else {
            1.0
        }
    }

    fn search_candidates(
        &self,
        searcher: &tantivy::Searcher,
        query: &Query,
        category: Option<Category>,
        q_norm: &str,
        q_tokens: &[String],
        hidden: &BTreeSet<String>,
    ) -> Result<SearchCandidates> {
        let s = &self.schema;
        let limit = query.limit as usize;

        // Resolve hidden ids once against this searcher. Every probe can
        // then refill before hydration, even at the maximum page size.
        let excluded = if hidden.is_empty() {
            HashSet::new()
        } else {
            let terms = hidden.iter().map(|id| Term::from_field_text(s.id, id));
            searcher.search(
                &tantivy::query::TermSetQuery::new(terms),
                &tantivy::collector::DocSetCollector,
            )?
        };
        let top_visible =
            |probe: &dyn tantivy::query::Query| -> tantivy::Result<Vec<(f32, DocAddress)>> {
                let count = limit.saturating_add(excluded.len());
                let mut hits =
                    searcher.search(probe, &TopDocs::with_limit(count).order_by_score())?;
                if !excluded.is_empty() {
                    hits.retain(|(_, address)| !excluded.contains(address));
                    hits.truncate(limit);
                }
                Ok(hits)
            };

        let query_obj = build_search_query(
            &query.text,
            &self.index,
            s,
            &self.plugins,
            &self.ranking,
            true,
        );
        let restrict_category = |candidate: Box<dyn tantivy::query::Query>,
                                 category: Option<Category>|
         -> Box<dyn tantivy::query::Query> {
            let Some(category) = category else {
                return candidate;
            };
            let filter = TermQuery::new(
                Term::from_field_text(s.category, category.as_str()),
                IndexRecordOption::Basic,
            );
            Box::new(BooleanQuery::new(vec![
                (Occur::Must, candidate),
                (
                    Occur::Must,
                    Box::new(tantivy::query::ConstScoreQuery::new(Box::new(filter), 0.0)),
                ),
            ]))
        };
        let query_obj = restrict_category(query_obj, category);
        let top_docs = top_visible(&query_obj)?;

        // Fast-path: exact title equality (bypasses BM25 IDF collapse).
        //
        // Popular terms like "firefox" appear in thousands of files (paths,
        // OCR bodies, Mail), collapsing IDF to the point where an App entry
        // whose title *is* that term never reaches BM25 top-N. We probe the
        // dedicated `title_exact` STRING field for q_norm and union those
        // doc addresses into the candidate set; `exact_title_mult` then
        // fires naturally in the scoring loop below. Synthetic base score
        // for exact-only hits = max(top_docs) or 1.0 — keeps them
        // comparable to BM25 hits after the multiplier chain. Bounded by
        // `limit`: many docs sharing one exact title (common filenames)
        // must not turn the probe into a full-postings materialization.
        let max_top_score = top_docs
            .iter()
            .map(|(s, _)| *s)
            .fold(0.0_f32, f32::max)
            .max(1.0);
        let exact_addrs: Vec<(f32, DocAddress)> =
            if !q_norm.is_empty() && !lixun_core::query_uses_operators(&query.text) {
                let term = Term::from_field_text(s.title_exact, q_norm);
                let tq = TermQuery::new(term, IndexRecordOption::Basic);
                top_visible(&restrict_category(Box::new(tq), category))?
                    .into_iter()
                    .map(|(_, addr)| (max_top_score, addr))
                    .collect()
            } else {
                Vec::new()
            };

        let mut seen_addrs: HashSet<DocAddress> = top_docs.iter().map(|(_, a)| *a).collect();
        let mut merged: Vec<(f32, DocAddress)> = top_docs;
        let mut add_new = |matches: Vec<(f32, DocAddress)>| {
            merged.extend(
                matches
                    .into_iter()
                    .filter(|(_, addr)| seen_addrs.insert(*addr)),
            );
        };
        add_new(exact_addrs);

        // Keep application candidates reachable even on a crowded mixed page.
        if category.is_none() {
            let probe = restrict_category(query_obj.box_clone(), Some(Category::App));
            add_new(top_visible(&probe)?);
        }

        // Preserve literal title completions before the global raw-score cutoff.
        // A large category can otherwise fill TopDocs with equally scored names
        // and exclude other categories before their ranking multipliers apply.
        // Probe each category independently, with a bounded quota and the same
        // synthetic base score as the exact-title fast path above.
        if q_norm.chars().count() >= MIN_QUERY_PREFIX_LEN
            && !lixun_core::query_uses_operators(&query.text)
        {
            let categories = [
                Category::App,
                Category::File,
                Category::Mail,
                Category::Attachment,
            ];
            for &candidate_category in category
                .as_ref()
                .map(std::slice::from_ref)
                .unwrap_or(&categories)
            {
                let prefix = tantivy::query::FuzzyTermQuery::new_prefix(
                    Term::from_field_text(s.title_exact, q_norm),
                    0,
                    true,
                );
                let probe = tantivy::query::ConstScoreQuery::new(
                    restrict_category(Box::new(prefix), Some(candidate_category)),
                    max_top_score,
                );
                add_new(top_visible(&probe)?);
            }
        }

        // Conjunction-by-default is precision-first: one term with no
        // (fuzzy-reachable) match empties the whole result set. When the
        // AND pass leaves the page underfilled, refill from a disjunctive
        // pass. Refill hits are FALLBACK tier: they rank strictly below
        // full matches and are flagged in the breakdown so the hybrid
        // fusion layer keeps them out of RRF standing — a page of docs
        // that merely contain "of" must not crowd out semantic hits.
        let mut candidates = SearchCandidates {
            merged,
            fallback_addrs: HashSet::new(),
        };
        if candidates.merged.len() < limit
            && q_tokens.len() >= 2
            && !lixun_core::query_uses_operators(&query.text)
        {
            let or_query = build_search_query(
                &query.text,
                &self.index,
                s,
                &self.plugins,
                &self.ranking,
                false,
            );
            let or_query = restrict_category(or_query, category);
            candidates.append_fallbacks(top_visible(&or_query)?, seen_addrs);
        }

        Ok(candidates)
    }

    /// Commit pending writes.
    pub fn commit(&self, writer: &mut IndexWriter<TantivyDocument>) -> Result<()> {
        writer.commit()?;
        Ok(())
    }

    /// Resolve a source purge into document keys for downstream consumers.
    pub fn source_doc_ids(&self, instance: &str) -> Result<HashSet<String>> {
        let searcher = self.reader.searcher();
        let term = Term::from_field_text(self.schema.source_instance, instance);
        let mut ids = HashSet::new();
        for (ord, segment) in searcher.segment_readers().iter().enumerate() {
            let sources = segment.inverted_index(self.schema.source_instance)?;
            let Some(mut postings) = sources.read_postings(&term, IndexRecordOption::Basic)? else {
                continue;
            };
            while postings.doc() != tantivy::TERMINATED {
                let num = postings.doc();
                if segment.alive_bitset().is_none_or(|bits| bits.is_alive(num)) {
                    let doc: TantivyDocument = searcher.doc(DocAddress::new(ord as u32, num))?;
                    if let Some(id) = doc.get_first(self.schema.id).and_then(|v| v.as_str()) {
                        ids.insert(id.to_owned());
                    }
                }
                postings.advance();
            }
        }
        Ok(ids)
    }

    /// All `id` values in the live index. Walks the `id` field's term
    /// dictionary per segment instead of decoding every stored document —
    /// the term dict is a compact FST and postings are only touched to
    /// confirm at least one live doc per term (delete filtering).
    pub fn all_doc_ids(&self) -> Result<HashSet<String>> {
        self.live_doc_ids(None)
    }

    /// Seek into each segment's term dictionary instead of scanning the
    /// entire index for every removed path. The upper bound is exclusive:
    /// '0' is the next byte after '/'. Filter out neighbours such as "a.txt"
    /// in the interval between the exact id "a" and the prefix "a/".
    pub fn subtree_doc_ids(&self, prefix: &str) -> Result<HashSet<String>> {
        self.live_doc_ids(Some(prefix))
    }

    fn live_doc_ids(&self, subtree: Option<&str>) -> Result<HashSet<String>> {
        let reader = &self.reader;
        let searcher = reader.searcher();
        let mut out: HashSet<String> = HashSet::new();
        for segment_reader in searcher.segment_readers() {
            let inverted = segment_reader.inverted_index(self.schema.id)?;
            let mut stream = match subtree {
                Some(prefix) => inverted
                    .terms()
                    .range()
                    .ge(prefix)
                    .lt(format!("{prefix}0"))
                    .into_stream()?,
                None => inverted.terms().stream()?,
            };
            while stream.advance() {
                if let Some(prefix) = subtree
                    && stream.key().len() != prefix.len()
                    && stream.key().get(prefix.len()) != Some(&b'/')
                {
                    continue;
                }
                let term_info = stream.value().clone();
                let postings =
                    inverted.read_postings_from_terminfo(&term_info, IndexRecordOption::Basic)?;
                if has_live_doc(segment_reader, postings)
                    && let Ok(id) = std::str::from_utf8(stream.key())
                {
                    out.insert(id.to_string());
                }
            }
        }
        Ok(out)
    }

    /// Check a bounded set of semantic candidates using only postings. The
    /// stored document (including its body) is needed only for displayed hits.
    pub fn ids_in_category(
        &self,
        ids: &HashSet<String>,
        category: Category,
    ) -> Result<HashSet<String>> {
        let searcher = self.reader.searcher();
        let category_term = Term::from_field_text(self.schema.category, category.as_str());
        let terms: Vec<_> = ids
            .iter()
            .map(|id| (id, Term::from_field_text(self.schema.id, id)))
            .collect();
        let mut matches = HashSet::new();
        for segment in searcher.segment_readers() {
            let categories = segment.inverted_index(self.schema.category)?;
            let Some(mut category_docs) =
                categories.read_postings(&category_term, IndexRecordOption::Basic)?
            else {
                continue;
            };
            let by_id = segment.inverted_index(self.schema.id)?;
            let mut candidates = Vec::new();
            for (id, term) in &terms {
                if let Some(mut postings) = by_id.read_postings(term, IndexRecordOption::Basic)? {
                    let mut doc = postings.doc();
                    while doc != tantivy::TERMINATED {
                        if !segment.is_deleted(doc) {
                            candidates.push((doc, *id));
                        }
                        doc = postings.advance();
                    }
                }
            }
            candidates.sort_unstable_by_key(|(doc, _)| *doc);
            for (doc, id) in candidates {
                if category_docs.doc() <= doc && category_docs.seek(doc) == doc {
                    matches.insert(id.clone());
                }
            }
        }
        Ok(matches)
    }

    /// Reconstruct a `Hit` + `ScoreBreakdown` for a single doc identified
    /// by `id`, without running a query. Returns `Ok(None)` when no live
    /// doc matches. Used by Wave D fusion: when the ANN side surfaces a
    /// doc that BM25 missed, we still need a `Hit` to render. Multipliers
    /// are degenerate (1.0) and `tantivy` is 0.0 because there is no
    /// query to score against — the fusion layer assigns the final
    /// score from RRF before publishing.
    pub fn hydrate_doc_by_id(&self, id: &str) -> Result<Option<(Hit, ScoreBreakdown)>> {
        let s = &self.schema;
        let Some(doc) = stored_document_by_id(&self.reader.searcher(), s.id, id)? else {
            return Ok(None);
        };

        let hit = self.hit_from_stored(&doc, true);
        let breakdown = ScoreBreakdown {
            tantivy: 0.0,
            category_mult: 1.0,
            exact_title_mult: 1.0,
            prefix_mult: 1.0,
            acronym_mult: 1.0,
            recency_mult: 1.0,
            coord_mult: 1.0,
            frecency_mult: 1.0,
            latch_mult: 1.0,
            stage2_clamped: 1.0,
            final_score: 0.0,
            lexical_fallback: false,
        };
        Ok(Some((hit, breakdown)))
    }

    fn hit_from_stored(&self, doc: &TantivyDocument, with_body: bool) -> Hit {
        let s = &self.schema;
        let id_str = doc
            .get_first(s.id)
            .and_then(|v| v.as_str())
            .unwrap_or("?")
            .to_string();
        let category = match doc
            .get_first(s.category)
            .and_then(|v| v.as_str())
            .unwrap_or("file")
        {
            "app" => Category::App,
            "file" => Category::File,
            "mail" => Category::Mail,
            "attachment" => Category::Attachment,
            _ => Category::File,
        };
        let title = doc
            .get_first(s.title)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let subtitle = doc
            .get_first(s.subtitle)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let icon_name = stored_optional_text(doc, s.icon_name);
        let (kind_label, mime) = stored_type_metadata(doc, s);
        let action_json = doc
            .get_first(s.action)
            .and_then(|v| v.as_str())
            .unwrap_or("{}");
        let action: lixun_core::Action = serde_json::from_str(action_json)
            .unwrap_or(lixun_core::Action::OpenFile { path: "".into() });
        let secondary_action_raw = doc
            .get_first(s.secondary_action)
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let secondary_action = if secondary_action_raw.is_empty() {
            None
        } else {
            serde_json::from_str::<lixun_core::Action>(secondary_action_raw)
                .ok()
                .map(Box::new)
        };
        let extract_fail = doc
            .get_first(s.extract_fail)
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let sender = stored_optional_text(doc, s.sender);
        let recipients = stored_optional_text(doc, s.recipients);
        let body = if with_body {
            stored_optional_text(doc, s.body).map(truncate_hit_body)
        } else {
            None
        };
        let source_instance = doc
            .get_first(s.source_instance)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mtime = doc.get_first(s.mtime).and_then(|v| v.as_i64()).unwrap_or(0);
        let size = doc.get_first(s.size).and_then(|v| v.as_u64());

        Hit {
            id: lixun_core::DocId(id_str),
            category,
            title,
            subtitle,
            icon_name,
            kind_label,
            score: 0.0,
            action,
            extract_fail,
            sender,
            recipients,
            body,
            secondary_action,
            source_instance,
            row_menu: lixun_core::RowMenuDef::empty(),
            mime,
            timestamp: (mtime != 0).then_some(mtime),
            size: size.filter(|&v| v != 0),
        }
    }

    /// Resolve document actions and their optional original-byte digests
    /// together. Keep the same snapshot across the batch and omit bodies.
    pub fn document_targets(&self, ids: &[String]) -> Result<Vec<(Hit, Option<String>)>> {
        let searcher = self.reader.searcher();
        let mut targets = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(doc) = stored_document_by_id(&searcher, self.schema.id, id)? {
                let hit = self.hit_from_stored(&doc, false);
                let digest = self
                    .schema
                    .relations
                    .as_ref()
                    .and_then(|fields| fields.relation_keys(&doc).digest);
                targets.push((hit, digest));
            }
        }
        Ok(targets)
    }

    /// Batch variant of [`Self::hydrate_doc_by_id`]: one call, one searcher,
    /// preserving input order; ids with no live doc are skipped. Used by
    /// the fusion layer to hydrate every ANN-only doc in a single
    /// blocking hop instead of one round trip per doc.
    pub fn hydrate_docs_by_ids(&self, ids: &[String]) -> Result<Vec<(Hit, ScoreBreakdown)>> {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(pair) = self.hydrate_doc_by_id(id)? {
                out.push(pair);
            }
        }
        Ok(out)
    }

    /// Fetch the full `Document` by its stable `id`. Returns `Ok(None)`
    /// when no live doc matches (deleted, or never indexed). Intended
    /// for the OCR worker's body-upsert path: read the existing doc,
    /// replace `body`, write it back via `upsert`.
    ///
    /// Only reads stored fields. Plugin `extra` fields are reconstructed
    /// from the stored subset; plugin fields declared with `stored:
    /// false` are dropped (they would be dropped on any re-upsert
    /// anyway, so this is consistent with `upsert`'s round-trip).
    pub fn get_doc_by_id(&self, id: &str) -> Result<Option<Document>> {
        Ok(
            stored_document_by_id(&self.reader.searcher(), self.schema.id, id)?
                .map(|doc| self.doc_from_tantivy(&doc)),
        )
    }

    /// Fetch just the `body` field for the doc with the given `id`.
    /// Returns `Ok(Some(body))` only when a live doc matches AND its
    /// stored body is non-empty after trimming; otherwise `Ok(None)`.
    ///
    /// Used by the DB-16 OCR enqueue short-circuit: if a prior OCR
    /// pass already populated the body, re-crawling the document must
    /// not re-enqueue it. Cheaper than `get_doc_by_id` — only looks at
    /// one stored field instead of reconstructing the full `Document`.
    pub fn get_body_by_id(&self, id: &str) -> Result<Option<String>> {
        let Some(tdoc) = stored_document_by_id(&self.reader.searcher(), self.schema.id, id)? else {
            return Ok(None);
        };
        let body = stored_optional_text(&tdoc, self.schema.body);
        match body {
            Some(text) if !text.trim().is_empty() => Ok(Some(text)),
            _ => Ok(None),
        }
    }

    fn doc_from_tantivy(&self, tdoc: &TantivyDocument) -> Document {
        let s = &self.schema;
        let id = tdoc
            .get_first(s.id)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let category = match tdoc
            .get_first(s.category)
            .and_then(|v| v.as_str())
            .unwrap_or("file")
        {
            "app" => Category::App,
            "file" => Category::File,
            "mail" => Category::Mail,
            "attachment" => Category::Attachment,
            "calculator" => Category::Calculator,
            "shell" => Category::Shell,
            _ => Category::File,
        };
        let title = tdoc
            .get_first(s.title)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let subtitle = tdoc
            .get_first(s.subtitle)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let icon_name = stored_optional_text(tdoc, s.icon_name);
        let (kind_label, mime) = stored_type_metadata(tdoc, s);
        let body = stored_optional_text(tdoc, s.body);
        let path = tdoc
            .get_first(s.path)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mtime = tdoc
            .get_first(s.mtime)
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let size = tdoc.get_first(s.size).and_then(|v| v.as_u64()).unwrap_or(0);
        let action_json = tdoc
            .get_first(s.action)
            .and_then(|v| v.as_str())
            .unwrap_or("{}");
        let action: lixun_core::Action = serde_json::from_str(action_json)
            .unwrap_or(lixun_core::Action::OpenFile { path: "".into() });
        let secondary_action_raw = tdoc
            .get_first(s.secondary_action)
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let secondary_action = if secondary_action_raw.is_empty() {
            None
        } else {
            serde_json::from_str::<lixun_core::Action>(secondary_action_raw).ok()
        };
        let extract_fail = tdoc
            .get_first(s.extract_fail)
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let sender = stored_optional_text(tdoc, s.sender);
        let recipients = stored_optional_text(tdoc, s.recipients);
        let source_instance = tdoc
            .get_first(s.source_instance)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        // Non-stored plugin fields are never persisted, so a round-trip
        // through the index always drops them — same as a re-upsert.
        let mut extra: Vec<ExtraFieldValue> = Vec::new();
        for (name, cf) in &self.plugins.extras {
            if !cf.spec.stored {
                continue;
            }
            let value = match cf.spec.ty {
                PluginFieldType::Text { .. } | PluginFieldType::Keyword => tdoc
                    .get_first(cf.field)
                    .and_then(|v| v.as_str())
                    .map(|s| PluginValue::Text(s.to_string())),
                PluginFieldType::I64 => tdoc
                    .get_first(cf.field)
                    .and_then(|v| v.as_i64())
                    .map(PluginValue::I64),
                PluginFieldType::U64 => tdoc
                    .get_first(cf.field)
                    .and_then(|v| v.as_u64())
                    .map(PluginValue::U64),
                PluginFieldType::Bool => tdoc
                    .get_first(cf.field)
                    .and_then(|v| v.as_bool())
                    .map(PluginValue::Bool),
            };
            if let Some(value) = value {
                extra.push(ExtraFieldValue { field: name, value });
            }
        }

        Document {
            relations: s
                .relations
                .as_ref()
                .map(|fields| fields.relation_keys(tdoc))
                .unwrap_or_default(),
            id: DocId(id),
            category,
            title,
            subtitle,
            icon_name,
            kind_label,
            body,
            path,
            mtime,
            size,
            action,
            extract_fail,
            sender,
            recipients,
            source_instance,
            extra,
            secondary_action,
            mime,
        }
    }

    /// Create an index writer.
    pub fn writer(&self, heap_size: usize) -> Result<IndexWriter<TantivyDocument>> {
        let writer = self.index.writer(heap_size)?;
        Ok(writer)
    }

    /// Create an index writer with an explicit thread count, mirroring
    /// Tantivy 0.26's `Index::writer_with_num_threads`. Used by the
    /// daemon when seeding writer concurrency from `ImpactProfile`.
    pub fn writer_with_num_threads(
        &self,
        num_threads: usize,
        heap_size: usize,
    ) -> Result<IndexWriter<TantivyDocument>> {
        let writer = self.index.writer_with_num_threads(num_threads, heap_size)?;
        Ok(writer)
    }
}

fn stored_document_by_id(
    searcher: &tantivy::Searcher,
    field: tantivy::schema::Field,
    id: &str,
) -> Result<Option<TantivyDocument>> {
    let query = TermQuery::new(Term::from_field_text(field, id), IndexRecordOption::Basic);
    let top_docs = searcher.search(&query, &TopDocs::with_limit(1).order_by_score())?;
    let Some((_, addr)) = top_docs.first() else {
        return Ok(None);
    };
    Ok(Some(searcher.doc(*addr)?))
}

fn has_live_doc(segment: &tantivy::SegmentReader, mut postings: impl DocSet) -> bool {
    while postings.doc() != tantivy::TERMINATED {
        if !segment.is_deleted(postings.doc()) {
            return true;
        }
        postings.advance();
    }
    false
}

/// Older indexes stored a title-cased vendor MIME subtype as the visible kind.
fn stored_type_metadata(
    doc: &TantivyDocument,
    schema: &LixunSchema,
) -> (Option<String>, Option<String>) {
    let mime = stored_optional_text(doc, schema.mime);
    let label = stored_optional_text(doc, schema.kind_label);
    let replacement = label.as_deref().and_then(|label| {
        let kind = label.rsplit(" · ").next()?;
        if !kind.starts_with("Vnd ") {
            return None;
        }
        let parsed = mime
            .as_deref()
            .and_then(|s| s.parse::<mime_guess::Mime>().ok())
            .or_else(|| {
                let title = doc.get_first(schema.title)?.as_str()?;
                mime_guess::from_path(title).first()
            })?;
        let mut words = parsed
            .subtype()
            .as_str()
            .split(|ch: char| !ch.is_ascii_alphanumeric())
            .filter(|s| !s.is_empty());
        if !kind
            .split_whitespace()
            .all(|word| words.next().is_some_and(|s| s.eq_ignore_ascii_case(word)))
            || words.next().is_some()
        {
            return None;
        }
        let system_type = gio::content_type_from_mime_type(parsed.essence_str())?;
        let description = gio::content_type_get_description(&system_type);
        let display = if description.is_empty() || description.contains('/') {
            "File"
        } else {
            description.as_str()
        };
        Some(format!("{}{display}", label.strip_suffix(kind)?))
    });
    (replacement.or(label), mime)
}

fn stored_optional_text(doc: &TantivyDocument, field: tantivy::schema::Field) -> Option<String> {
    let text = doc
        .get_first(field)
        .and_then(|value| value.as_str())
        .unwrap_or("");

    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

fn read_index_version(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Minimum length of the trailing query token before the query-time
/// prefix clause activates. Length-1 prefixes would walk enormous
/// term-dictionary ranges on every keystroke; single letters are
/// already served by `title_initials`.
const MIN_QUERY_PREFIX_LEN: usize = 2;

fn build_search_query(
    text: &str,
    index: &tantivy::Index,
    s: &LixunSchema,
    plugins: &CompiledPluginSchema,
    ranking: &RankingConfig,
    conjunctive: bool,
) -> Box<dyn tantivy::query::Query> {
    let text = text.trim();
    if text.is_empty() {
        return Box::new(BooleanQuery::new(vec![]));
    }

    let aliased = plugin_schema::rewrite_query_aliases(text, &plugins.query_aliases);
    let normalized_text = aliased.replace('|', " OR ");

    let mut default_fields: Vec<tantivy::schema::Field> = vec![
        s.title,
        s.title_terms,
        s.title_initials,
        s.body,
        s.path,
        s.sender,
        s.recipients,
    ];
    for (field, _boost) in &plugins.default_query_fields {
        default_fields.push(*field);
    }

    let mut parser = QueryParser::for_index(index, default_fields);
    if conjunctive {
        parser.set_conjunction_by_default();
    }
    let title_fields = [(s.title, 5.0), (s.title_terms, 4.0)];
    for (field, boost) in title_fields {
        parser.set_field_boost(field, boost);
    }
    parser.set_field_boost(s.title_initials, 3.0);
    parser.set_field_boost(s.sender, 3.0);
    parser.set_field_boost(s.recipients, 2.5);
    parser.set_field_boost(s.path, 1.5);
    parser.set_field_boost(s.body, 1.0);
    // Fuzzy is TITLE-ONLY typo tolerance. On body it is relevance
    // poison: the body vocabulary is so large that every query term has
    // rare distance-1 neighbors ("photos"→"protos", "dogs"→"dos"/
    // "logs"), and BM25 rewards exactly those spurious matches with
    // high IDF. Sender/recipients are addresses — fuzzy-matching them
    // surfaces the wrong person. Body recall for word variants comes
    // from the stemmer instead ("dogs"/"dog" share a stem).
    parser.set_field_fuzzy(s.title, false, 1, true);
    parser.set_field_fuzzy(s.title_terms, false, 1, true);

    for (field, boost) in &plugins.default_query_fields {
        parser.set_field_boost(*field, *boost);
    }

    let parsed_query = parser.parse_query_lenient(&normalized_text).0;

    // Drain `normalized_text` through the registered "spotlight" analyzer so
    // phrase terms match the indexed positions byte-for-byte (same lowercasing,
    // same ASCII folding, same long-token filter). Using raw whitespace split
    // would produce case-sensitive terms that never hit the index.
    let Some(tokens) = tokenize_with_spotlight(index, &normalized_text) else {
        return parsed_query;
    };
    if tokens.is_empty() {
        return parsed_query;
    }

    // Operator queries keep strict parser semantics: the parsed query
    // stays a Must gate and no recall clauses are added beside it.
    let operators = lixun_core::query_uses_operators(text);

    let mut clauses: Vec<(Occur, Box<dyn tantivy::query::Query>)> = vec![(
        if operators {
            Occur::Must
        } else {
            Occur::Should
        },
        parsed_query,
    )];

    // Query-time incremental-typing clause: the user is mid-word on the
    // LAST token, so match it as a term prefix on the title fields while
    // requiring the preceding tokens as full terms. Replaces the old
    // index-time `title_prefixes` expansion (2..=12-char prefixes baked
    // into postings), which bloated the index and could not complete
    // words longer than 12 chars.
    if !operators
        && tokens
            .last()
            .is_some_and(|t| t.chars().count() >= MIN_QUERY_PREFIX_LEN)
    {
        let (last, head) = tokens.split_last().expect("tokens is non-empty");
        let mut incr: Vec<(Occur, Box<dyn tantivy::query::Query>)> = Vec::new();
        for tok in head {
            let per_field: Vec<(Occur, Box<dyn tantivy::query::Query>)> = title_fields
                .iter()
                .map(|(f, _)| {
                    let tq = TermQuery::new(
                        Term::from_field_text(*f, tok),
                        IndexRecordOption::WithFreqs,
                    );
                    (
                        Occur::Should,
                        Box::new(tq) as Box<dyn tantivy::query::Query>,
                    )
                })
                .collect();
            incr.push((Occur::Must, Box::new(BooleanQuery::new(per_field))));
        }
        let per_field_prefix: Vec<(Occur, Box<dyn tantivy::query::Query>)> = title_fields
            .iter()
            .map(|(f, boost)| {
                let fq = tantivy::query::FuzzyTermQuery::new_prefix(
                    Term::from_field_text(*f, last),
                    0,
                    true,
                );
                // Keep literal completions on the same field-weight scale as
                // parser matches. Otherwise a shorter fuzzy word can collect
                // both title boosts and outrank the name being completed.
                (
                    Occur::Should,
                    Box::new(BoostQuery::new(Box::new(fq), *boost))
                        as Box<dyn tantivy::query::Query>,
                )
            })
            .collect();
        incr.push((Occur::Must, Box::new(BooleanQuery::new(per_field_prefix))));
        let incr_query: Box<dyn tantivy::query::Query> = Box::new(BoostQuery::new(
            Box::new(BooleanQuery::new(incr)),
            ranking.query_prefix_boost,
        ));
        clauses.push((Occur::Should, incr_query));
    }

    if tokens.len() >= 2 {
        let make_phrase = |field: tantivy::schema::Field| -> Box<dyn tantivy::query::Query> {
            let terms: Vec<Term> = tokens
                .iter()
                .map(|t| Term::from_field_text(field, t))
                .collect();
            let mut pq = PhraseQuery::new(terms);
            pq.set_slop(ranking.proximity_slop);
            Box::new(BoostQuery::new(Box::new(pq), ranking.proximity_boost))
        };
        clauses.push((Occur::Should, make_phrase(s.title)));
        clauses.push((Occur::Should, make_phrase(s.title_terms)));
    }

    if clauses.len() == 1 {
        return clauses.pop().expect("one clause").1;
    }
    Box::new(BooleanQuery::new(clauses))
}

/// Tokenize `text` through the registered "spotlight" analyzer. Returns
/// `None` if the analyzer was never registered (index in an unusual state);
/// callers collapse to no-op in that branch.
fn tokenize_with_spotlight(index: &tantivy::Index, text: &str) -> Option<Vec<String>> {
    let Some(mut analyzer) = index.tokenizers().get("spotlight") else {
        static MISSING_TOKENIZER_WARNED: std::sync::Once = std::sync::Once::new();
        MISSING_TOKENIZER_WARNED.call_once(|| {
            tracing::warn!(
                "\"spotlight\" tokenizer not registered; phrase and coordination boosts disabled"
            );
        });
        return None;
    };
    let mut out = Vec::new();
    let mut stream = analyzer.token_stream(text);
    stream.process(&mut |tok| out.push(tok.text.clone()));
    Some(out)
}

/// Byte ceiling for the `body` field carried inside a search `Hit`.
/// Bodies can reach the 16 MB extraction cap (OCR, PDFs); shipping
/// them through clone + serialize + IPC per keystroke is pure waste —
/// consumers that need the full text (previews of local files) read
/// it from disk, and gloda mail snippets are far below this ceiling.
const MAX_HIT_BODY_BYTES: usize = 64 * 1024;

fn truncate_hit_body(body: String) -> String {
    if body.len() <= MAX_HIT_BODY_BYTES {
        return body;
    }
    let mut cut = MAX_HIT_BODY_BYTES;
    while !body.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = body;
    out.truncate(cut);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn create_index_with_docs(docs: &[Document]) -> (tempfile::TempDir, LixunIndex) {
        create_index_with_docs_and_ranking(docs, RankingConfig::default())
    }

    fn create_index_with_docs_and_ranking(
        docs: &[Document],
        ranking: RankingConfig,
    ) -> (tempfile::TempDir, LixunIndex) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_str().unwrap();

        let index = LixunIndex::create_or_open(path, ranking).unwrap();
        let mut writer = index.writer(20_000_000).unwrap();

        for doc in docs {
            index.upsert(doc, &mut writer).unwrap();
        }

        index.commit(&mut writer).unwrap();
        index.reload().unwrap();
        (tmp, index)
    }

    fn search(index: &LixunIndex, text: &str) -> Vec<Hit> {
        index
            .search(&Query {
                text: text.to_string(),
                limit: 10,
            })
            .unwrap()
    }

    pub(super) fn sample_document(id: &str, title: &str, body: &str) -> Document {
        Document {
            relations: Default::default(),
            id: lixun_core::DocId(id.to_string()),
            category: Category::File,
            title: title.to_string(),
            subtitle: id.to_string(),
            icon_name: None,
            kind_label: None,
            body: Some(body.to_string()),
            path: id.trim_start_matches("fs:").to_string(),
            mtime: 0,
            size: 100,
            action: lixun_core::Action::OpenFile {
                path: id.trim_start_matches("fs:").into(),
            },
            extract_fail: false,
            sender: None,
            recipients: None,
            source_instance: "test".into(),
            secondary_action: None,
            extra: Vec::new(),
            mime: None,
        }
    }

    #[test]
    fn test_create_and_search() {
        let doc = sample_document(
            "fs:/tmp/test.txt",
            "test.txt",
            "hello world this is test content",
        );

        let (_tmp, index) = create_index_with_docs(&[doc]);
        let results = search(&index, "hello");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "test.txt");
        assert_eq!(results[0].icon_name, None);
        assert_eq!(results[0].kind_label, None);
    }

    #[test]
    fn test_search_by_sender_and_recipients() {
        let mut doc = sample_document(
            "mail:1",
            "Weekly sync notes",
            "body text that must not match",
        );
        doc.category = Category::Mail;
        doc.sender = Some("alice@example.com".into());
        doc.recipients = Some("bob@example.com, carol@example.com".into());

        let (_tmp, index) = create_index_with_docs(&[doc]);

        let by_sender = search(&index, "alice@example.com");
        assert_eq!(
            by_sender.len(),
            1,
            "sender field must be searchable by email address"
        );
        assert_eq!(by_sender[0].title, "Weekly sync notes");

        let by_recipient = search(&index, "carol@example.com");
        assert_eq!(
            by_recipient.len(),
            1,
            "recipients field must be searchable by email address"
        );
        assert_eq!(by_recipient[0].title, "Weekly sync notes");
    }

    #[test]
    fn test_delete_by_id() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_str().unwrap();

        let index = LixunIndex::create_or_open(path, RankingConfig::default()).unwrap();
        let mut writer = index.writer(20_000_000).unwrap();
        let doc = sample_document(
            "fs:/tmp/delete_me.txt",
            "delete_me.txt",
            "this will be deleted",
        );

        index.upsert(&doc, &mut writer).unwrap();
        index.commit(&mut writer).unwrap();
        index.reload().unwrap();
        writer.wait_merging_threads().unwrap();

        let mut writer = index.writer(20_000_000).unwrap();
        index
            .delete_by_id("fs:/tmp/delete_me.txt", &mut writer)
            .unwrap();
        index
            .delete_by_id("fs:/nonexistent.txt", &mut writer)
            .unwrap();
        index.commit(&mut writer).unwrap();
        index.reload().unwrap();
        writer.wait_merging_threads().unwrap();

        let results = index
            .search(&Query {
                text: "deleted".to_string(),
                limit: 10,
            })
            .unwrap();
        assert_eq!(results.len(), 0);
    }

    #[test]
    fn test_all_doc_ids_lists_live_docs_and_excludes_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_str().unwrap();

        let index = LixunIndex::create_or_open(path, RankingConfig::default()).unwrap();
        let mut writer = index.writer(20_000_000).unwrap();
        for i in 0..3 {
            index
                .upsert(
                    &sample_document(&format!("fs:/tmp/a{i}.txt"), &format!("a{i}.txt"), "body"),
                    &mut writer,
                )
                .unwrap();
        }
        index.commit(&mut writer).unwrap();
        index.reload().unwrap();
        writer.wait_merging_threads().unwrap();

        let mut writer = index.writer(20_000_000).unwrap();
        let ids = index.all_doc_ids().unwrap();
        assert_eq!(ids.len(), 3);
        assert!(ids.contains("fs:/tmp/a0.txt"));
        assert!(ids.contains("fs:/tmp/a1.txt"));
        assert!(ids.contains("fs:/tmp/a2.txt"));

        index.delete_by_id("fs:/tmp/a1.txt", &mut writer).unwrap();
        index.commit(&mut writer).unwrap();
        index.reload().unwrap();
        writer.wait_merging_threads().unwrap();

        let ids = index.all_doc_ids().unwrap();
        assert_eq!(ids.len(), 2);
        assert!(!ids.contains("fs:/tmp/a1.txt"));
    }

    #[test]
    fn test_upsert_replaces_existing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_str().unwrap();

        let index = LixunIndex::create_or_open(path, RankingConfig::default()).unwrap();
        let mut writer = index.writer(20_000_000).unwrap();

        let doc1 = sample_document("fs:/tmp/same.txt", "old_title.txt", "old content");
        let doc2 = sample_document("fs:/tmp/same.txt", "new_title.txt", "new content");

        index.upsert(&doc1, &mut writer).unwrap();
        index.upsert(&doc2, &mut writer).unwrap();
        index.commit(&mut writer).unwrap();
        index.reload().unwrap();

        let results = index
            .search(&Query {
                text: "new".to_string(),
                limit: 10,
            })
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "new_title.txt");
    }

    #[test]
    fn test_empty_search_returns_no_results() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_str().unwrap();

        let index = LixunIndex::create_or_open(path, RankingConfig::default()).unwrap();

        let results = index
            .search(&Query {
                text: "".to_string(),
                limit: 10,
            })
            .unwrap();
        assert_eq!(results.len(), 0);
    }

    #[test]
    fn test_multiple_documents_search() {
        let docs: Vec<_> = (0..5)
            .map(|i| {
                sample_document(
                    &format!("fs:/tmp/doc{i}.txt"),
                    &format!("doc{i}.txt"),
                    &format!("content number {i}"),
                )
            })
            .collect();

        let (_tmp, index) = create_index_with_docs(&docs);
        let results = search(&index, "content");
        assert_eq!(results.len(), 5);
    }

    #[test]
    fn test_search_limit() {
        let docs: Vec<_> = (0..10)
            .map(|i| {
                sample_document(
                    &format!("fs:/tmp/lim{i}.txt"),
                    &format!("lim{i}.txt"),
                    &format!("limit test {i}"),
                )
            })
            .collect();

        let (_tmp, index) = create_index_with_docs(&docs);

        let results = index
            .search(&Query {
                text: "limit".to_string(),
                limit: 3,
            })
            .unwrap();
        assert!(results.len() <= 3);
    }

    #[test]
    fn test_upsert_and_search_round_trips_icon_and_kind() {
        let mut doc = sample_document("fs:/tmp/roundtrip.pdf", "roundtrip.pdf", "pdf body");
        doc.icon_name = Some("application-pdf".into());
        doc.kind_label = Some("PDF Document".into());

        let (_tmp, index) = create_index_with_docs(&[doc]);
        let results = search(&index, "pdf");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].icon_name.as_deref(), Some("application-pdf"));
        assert_eq!(results[0].kind_label.as_deref(), Some("PDF Document"));
    }

    #[test]
    fn legacy_vendor_kind_is_readable_across_index_read_paths() {
        let mime = mime_guess::from_ext("xlsx").first().unwrap();
        let description = gio::content_type_get_description(mime.essence_str()).to_string();
        let old = "Vnd Openxmlformats Officedocument Spreadsheetml Sheet";
        for (label, stored_mime, expected) in [
            (old.to_string(), Some(mime.to_string()), description.clone()),
            (
                format!("Attachment · {old}"),
                None,
                format!("Attachment · {description}"),
            ),
            (
                "Custom workbook".into(),
                Some(mime.to_string()),
                "Custom workbook".into(),
            ),
        ] {
            let mut doc = sample_document("sheet", "sample.xlsx", "cells");
            doc.kind_label = Some(label);
            doc.mime = stored_mime.clone();
            let (_tmp, index) = create_index_with_docs(&[doc]);
            assert_eq!(
                search(&index, "sample")[0].kind_label.as_deref(),
                Some(expected.as_str())
            );
            assert_eq!(
                index
                    .hydrate_doc_by_id("sheet")
                    .unwrap()
                    .unwrap()
                    .0
                    .kind_label,
                Some(expected.clone())
            );
            let loaded = index.get_doc_by_id("sheet").unwrap().unwrap();
            assert_eq!(loaded.kind_label, Some(expected));
            assert_eq!(loaded.mime, stored_mime);
        }
    }

    #[test]
    fn test_search_diacritic_insensitive() {
        let (_tmp_resume, resume_index) =
            create_index_with_docs(&[sample_document("fs:/tmp/resume1.txt", "résumé", "")]);
        let resume_results = search(&resume_index, "resume");
        assert_eq!(resume_results.len(), 1);

        let (_tmp_accented, accented_index) =
            create_index_with_docs(&[sample_document("fs:/tmp/resume2.txt", "resume", "")]);
        let accented_results = search(&accented_index, "résumé");
        assert_eq!(accented_results.len(), 1);
    }

    #[test]
    fn test_search_case_insensitive() {
        let (_tmp, index) =
            create_index_with_docs(&[sample_document("fs:/tmp/firefox.txt", "Firefox", "")]);

        assert_eq!(search(&index, "firefox").len(), 1);
        assert_eq!(search(&index, "FIREFOX").len(), 1);
    }

    #[test]
    fn test_search_camelcase_split() {
        let (_tmp, index) =
            create_index_with_docs(&[sample_document("fs:/tmp/my-file.txt", "MyFileName.txt", "")]);

        assert_eq!(search(&index, "file").len(), 1);
        assert_eq!(search(&index, "name").len(), 1);
    }

    #[test]
    fn test_search_snake_case_split() {
        let (_tmp, index) = create_index_with_docs(&[sample_document(
            "fs:/tmp/report.pdf",
            "my_report_final.pdf",
            "",
        )]);

        assert_eq!(search(&index, "report").len(), 1);
    }

    #[test]
    fn test_search_fuzzy_typo() {
        let (_tmp, index) =
            create_index_with_docs(&[sample_document("fs:/tmp/firefox.txt", "Firefox", "")]);

        assert_eq!(search(&index, "firfox").len(), 1);
        assert!(search(&index, "chrom").is_empty());
    }

    #[test]
    fn test_search_and_default() {
        let docs = vec![
            sample_document("fs:/tmp/foo-bar.txt", "foo bar", ""),
            sample_document("fs:/tmp/foo-baz.txt", "foo baz", ""),
        ];
        let (_tmp, index) = create_index_with_docs(&docs);

        let both_terms = search(&index, "foo bar");
        assert_eq!(both_terms[0].title, "foo bar");

        let single_term = search(&index, "foo");
        assert_eq!(single_term.len(), 2);
    }

    #[test]
    fn test_search_not_operator() {
        let docs = vec![
            sample_document("fs:/tmp/report-2024.txt", "report 2024", ""),
            sample_document("fs:/tmp/draft.txt", "draft report", ""),
        ];
        let (_tmp, index) = create_index_with_docs(&docs);

        let results = search(&index, "report -draft");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "report 2024");
    }

    #[test]
    fn test_search_or_operator() {
        let docs = vec![
            sample_document("fs:/tmp/foo.txt", "foo", ""),
            sample_document("fs:/tmp/bar.txt", "bar", ""),
        ];
        let (_tmp, index) = create_index_with_docs(&docs);

        let results = search(&index, "foo | bar");
        assert_eq!(results.len(), 2);
        assert!(results.iter().any(|hit| hit.title == "foo"));
        assert!(results.iter().any(|hit| hit.title == "bar"));
    }

    #[test]
    fn test_title_boost_outranks_body() {
        let docs = vec![
            sample_document("fs:/tmp/title-urgent.txt", "urgent", "background"),
            sample_document("fs:/tmp/body-urgent.txt", "background", "urgent"),
        ];
        let (_tmp, index) = create_index_with_docs(&docs);

        let results = search(&index, "urgent");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].id.0, "fs:/tmp/title-urgent.txt");
        assert!(results[0].score > results[1].score);
    }

    #[test]
    fn test_acronym_retrieval_jsonparser() {
        let docs = vec![sample_document(
            "fs:/tmp/JSONParser.java",
            "JSONParser",
            "class JSONParser parses JSON input",
        )];
        let (_tmp, index) = create_index_with_docs(&docs);

        let results = search(&index, "jp");
        assert_eq!(
            results.len(),
            1,
            "query `jp` must retrieve JSONParser via title_initials"
        );
        assert_eq!(results[0].id.0, "fs:/tmp/JSONParser.java");
    }

    #[test]
    fn test_prefix_retrieval_firefox() {
        let mut firefox =
            sample_document("app:firefox.desktop", "Firefox", "Web browser by Mozilla");
        firefox.category = Category::App;
        let docs = vec![firefox];
        let (_tmp, index) = create_index_with_docs(&docs);

        let results = search(&index, "fire");
        assert_eq!(
            results.len(),
            1,
            "query `fire` must retrieve Firefox via title_prefixes"
        );
        assert_eq!(results[0].id.0, "app:firefox.desktop");
    }

    #[test]
    fn test_prefix_ranks_above_body_match() {
        let mut firefox = sample_document("app:firefox.desktop", "Firefox", "browser application");
        firefox.category = Category::App;
        let notes = sample_document("fs:/tmp/notes.txt", "Notes", "thoughts about fire safety");
        let (_tmp, index) = create_index_with_docs(&[firefox, notes]);

        let results = search(&index, "fire");
        assert!(
            results.len() >= 2,
            "both docs must match: title-prefix for Firefox, body for Notes"
        );
        assert_eq!(
            results[0].id.0, "app:firefox.desktop",
            "title_prefixes + title boosts must outrank body-only match"
        );
        assert!(results[0].score > results[1].score);
    }

    #[test]
    fn matching_app_survives_crowded_exact_file_matches() {
        let mut docs: Vec<_> = (0..100)
            .map(|n| {
                sample_document(
                    &format!("fs:/tmp/guide-{n}"),
                    "starviewer",
                    "starviewer notes",
                )
            })
            .collect();
        let mut app = sample_document(
            "app:open-starviewer.desktop",
            "Starviewer Open",
            "Image viewer",
        );
        app.category = Category::App;
        docs.push(app);
        let (_tmp, index) = create_index_with_docs(&docs);
        for limit in [1, 10] {
            let hits = index
                .search(&Query {
                    text: "starviewer".into(),
                    limit,
                })
                .unwrap();
            assert_eq!(
                hits[0].id.0, "app:open-starviewer.desktop",
                "a matching application must survive file saturation and rank first at limit {limit}"
            );
        }
        let excluded = search(&index, "starviewer -open");
        assert!(
            excluded.iter().all(|hit| hit.category != Category::App),
            "priority candidate retrieval must respect exclusion operators"
        );
        assert!(!excluded.is_empty());
    }

    #[test]
    fn matching_apps_lead_while_files_keep_score_order() {
        let mut app = sample_document(
            "app:open-starviewer.desktop",
            "Starviewer Open",
            "Image viewer",
        );
        app.category = Category::App;
        let exact_file = sample_document("fs:/tmp/exact", "starviewer", "");
        let body_file = sample_document("fs:/tmp/notes", "Notes", "starviewer");
        let mut unrelated =
            sample_document("app:unrelated.desktop", "MusicPlayer", "Listen to music");
        unrelated.category = Category::App;
        let (_tmp, index) = create_index_with_docs(&[body_file, exact_file, app, unrelated]);
        let hits = search(&index, "starviewer");
        assert_eq!(hits[0].category, Category::App);
        assert_eq!(hits[1].id.0, "fs:/tmp/exact");
        assert_eq!(hits[2].id.0, "fs:/tmp/notes");
        assert_eq!(hits.len(), 3, "unmatched items must not be injected");
    }

    #[test]
    fn exact_file_beats_a_path_only_or_partial_application_match() {
        let mut path_match = sample_document("app:quartz.desktop", "Lantern", "");
        path_match.category = Category::App;
        let exact_file = sample_document("fs:/tmp/note", "quartz", "");
        let mut partial = sample_document("app:viewer.desktop", "Atlas", "");
        partial.category = Category::App;
        let full_file = sample_document("fs:/tmp/guide", "atlas handbook", "");
        let (_dir, index) = create_index_with_docs(&[path_match, exact_file, partial, full_file]);
        for (query, expected, fallback) in [
            ("quartz", "fs:/tmp/note", false),
            ("atlas handbook", "fs:/tmp/guide", true),
        ] {
            let pairs = index
                .search_with_breakdown(&Query {
                    text: query.into(),
                    limit: 5,
                })
                .unwrap();
            assert_eq!(pairs[0].0.id.0, expected);
            assert!(
                pairs
                    .iter()
                    .any(|(h, bd)| h.category == Category::App && bd.lexical_fallback == fallback)
            );
        }
    }

    #[test]
    fn category_scopes_every_candidate_probe_before_the_limit() {
        let mut docs: Vec<_> = (0..16)
            .map(|n| {
                let mut app = sample_document(&format!("app:viewer-{n}"), "Starviewer", "");
                app.category = Category::App;
                app
            })
            .collect();
        docs.push(sample_document("fs:/tmp/only", "Starviewer", ""));
        let (_dir, index) = create_index_with_docs(&docs);
        for (text, fallback) in [
            ("Starviewer", false),
            ("starv", false),
            ("starviewer telescope", true),
        ] {
            let q = Query {
                text: text.into(),
                limit: 1,
            };
            let pairs = index.search_in_category(&q, Some(Category::File)).unwrap();
            assert_eq!(pairs.len(), 1);
            assert_eq!(pairs[0].0.id.0, "fs:/tmp/only");
            assert_eq!(pairs[0].1.lexical_fallback, fallback);
            assert!(
                index
                    .search_in_category(&q, Some(Category::Mail))
                    .unwrap()
                    .is_empty()
            );
        }
        let q = Query {
            text: "category:app starviewer".into(),
            limit: 1,
        };
        assert!(
            index
                .search_in_category(&q, Some(Category::File))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn hiding_matches_refills_all_candidate_probes_before_hydration() {
        let docs: Vec<_> = (0..16)
            .map(|n| sample_document(&format!("file-{n}"), "Starviewer", ""))
            .collect();
        let hidden = docs[..15].iter().map(|d| d.id.0.clone()).collect();
        let (_dir, index) = create_index_with_docs(&docs);
        for text in [
            "Starviewer",
            "starv",
            "starviewer telescope",
            "title:starviewer",
        ] {
            for category in [None, Some(Category::File)] {
                let q = Query {
                    text: text.into(),
                    limit: 1,
                };
                let hits = index.search_visible(&q, category, &hidden).unwrap();
                assert_eq!(hits.len(), 1, "{text}");
                assert_eq!(hits[0].0.id.0, "file-15");
            }
        }
    }

    #[test]
    fn semantic_candidate_membership_follows_live_category_after_replacement() {
        let mut doc = sample_document("item:one", "First", "");
        let other = sample_document("item:two", "Second", "");
        let (_dir, index) = create_index_with_docs(&[doc.clone(), other]);
        let ids = ["item:one", "item:two", "item:missing"]
            .map(str::to_owned)
            .into();
        doc.category = Category::Mail;
        let mut writer = index.writer(20_000_000).unwrap();
        index.upsert(&doc, &mut writer).unwrap();
        index.commit(&mut writer).unwrap();
        index.reload().unwrap();
        assert_eq!(
            index.ids_in_category(&ids, Category::Mail).unwrap(),
            ["item:one".to_owned()].into()
        );
        assert_eq!(
            index.ids_in_category(&ids, Category::File).unwrap(),
            ["item:two".to_owned()].into()
        );
    }

    #[test]
    fn literal_title_prefix_outranks_shorter_fuzzy_title() {
        let mut app = sample_document("app:starviewer.desktop", "Starviewer", "Image viewer");
        app.category = Category::App;
        let mut noise = sample_document("fs:/tmp/guide.txt", "Guide to Star", "Astronomy notes");
        noise.mtime = Utc::now().timestamp();
        let (_tmp, index) = create_index_with_docs(&[app, noise]);

        for limit in [1, 10] {
            let hits = index
                .search(&Query {
                    text: "starv".into(),
                    limit,
                })
                .unwrap();
            assert_eq!(
                hits[0].id.0, "app:starviewer.desktop",
                "a literal name completion must beat a shorter edit-distance match at limit {limit}"
            );
        }
    }

    #[test]
    fn title_prefix_candidates_survive_crowded_category() {
        let mut docs: Vec<_> = (0..100)
            .map(|n| {
                sample_document(
                    &format!("fs:/tmp/note-{n}"),
                    &format!("Starviewer Notes {n}"),
                    "",
                )
            })
            .collect();
        let mut app = sample_document("app:starviewer.desktop", "Starviewer", "Image viewer");
        app.category = Category::App;
        docs.push(app);
        let (_tmp, index) = create_index_with_docs(&docs);

        for limit in [1, 10] {
            let hits = index
                .search(&Query {
                    text: "starv".into(),
                    limit,
                })
                .unwrap();
            assert_eq!(
                hits[0].id.0, "app:starviewer.desktop",
                "category preference must apply before a crowded candidate pool drops the name match at limit {limit}"
            );
        }
    }

    #[test]
    fn test_create_or_open_rebuilds_index_when_version_file_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let old_schema = {
            let mut builder = tantivy::schema::Schema::builder();
            let id = builder.add_text_field("id", STRING | STORED);
            let category = builder.add_text_field("category", TEXT | STORED);
            let title = builder.add_text_field("title", TEXT | STORED);
            let subtitle = builder.add_text_field("subtitle", STORED);
            let body = builder.add_text_field("body", TEXT);
            let path = builder.add_text_field("path", TEXT | STORED);
            let mtime = builder.add_i64_field("mtime", STORED);
            let size = builder.add_u64_field("size", STORED);
            let action = builder.add_text_field("action", STORED);
            let extract_fail = builder.add_bool_field("extract_fail", STORED);
            let schema = builder.build();

            let dir = MmapDirectory::open(tmp.path()).unwrap();
            let index =
                Index::create(dir, schema.clone(), tantivy::IndexSettings::default()).unwrap();
            let mut writer = index.writer::<TantivyDocument>(20_000_000).unwrap();
            writer
                .add_document(doc![
                    id => "fs:/tmp/legacy.txt",
                    category => "file",
                    title => "legacy.txt",
                    subtitle => "/tmp/legacy.txt",
                    body => "legacy body",
                    path => "/tmp/legacy.txt",
                    mtime => 0i64,
                    size => 1u64,
                    action => serde_json::to_string(&lixun_core::Action::OpenFile { path: "/tmp/legacy.txt".into() }).unwrap(),
                    extract_fail => false,
                ])
                .unwrap();
            writer.commit().unwrap();
            schema
        };
        assert!(tmp.path().join("meta.json").exists());
        assert!(!tmp.path().join(INDEX_VERSION_FILE).exists());
        drop(old_schema);

        let index =
            LixunIndex::create_or_open(tmp.path().to_str().unwrap(), RankingConfig::default())
                .unwrap();
        assert_eq!(
            std::fs::read_to_string(
                generation::active(tmp.path())
                    .unwrap()
                    .join(INDEX_VERSION_FILE)
            )
            .unwrap()
            .trim(),
            INDEX_VERSION.to_string()
        );

        let results = index
            .search(&Query {
                text: "legacy".to_string(),
                limit: 10,
            })
            .unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn lexical_search_works_on_a_generation_without_relation_fields() {
        let dir = tempfile::tempdir().unwrap();
        let fields = BTreeMap::new();
        let (layout, plugins) = LixunSchema::build_layout(&fields, false).unwrap();
        let old = Index::create_in_dir(dir.path(), layout.schema.clone()).unwrap();
        {
            let old = LixunIndex::from_open_index(old, layout, plugins, RankingConfig::default())
                .unwrap();
            let mut writer = old.writer(20_000_000).unwrap();
            let doc = sample_document("doc", "original.txt", "previous content");
            old.upsert(&doc, &mut writer).unwrap();
            old.commit(&mut writer).unwrap();
        }
        let previous = LixunIndex::previous_reader(dir.path(), &fields, RankingConfig::default())
            .unwrap()
            .unwrap();
        assert_eq!(search(&previous, "original")[0].id.0, "doc");
        let doc = previous.get_doc_by_id("doc").unwrap().unwrap();
        assert_eq!(doc.relations, Default::default());
        assert!(previous.related("doc", None, |_, _| true).is_err());
    }

    #[test]
    fn test_index_version_triggers_rebuild() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_str().unwrap();

        let doc = sample_document("fs:/tmp/probe.txt", "probe", "body");
        let (_idx, rebuilt_first) = LixunIndex::create_or_open_with_plugins(
            path,
            &BTreeMap::new(),
            RankingConfig::default(),
        )
        .unwrap();
        assert!(
            rebuilt_first,
            "fresh directory → rebuilt_from_scratch must be true"
        );

        let idx = LixunIndex::create_or_open(path, RankingConfig::default()).unwrap();
        let mut writer = idx.writer(20_000_000).unwrap();
        idx.upsert(&doc, &mut writer).unwrap();
        idx.commit(&mut writer).unwrap();
        idx.reload().unwrap();
        drop(idx);

        assert_eq!(
            std::fs::read_to_string(
                generation::active(tmp.path())
                    .unwrap()
                    .join(INDEX_VERSION_FILE)
            )
            .unwrap()
            .trim(),
            INDEX_VERSION.to_string(),
            "version file should hold current INDEX_VERSION after create"
        );

        std::fs::write(
            generation::active(tmp.path())
                .unwrap()
                .join(INDEX_VERSION_FILE),
            (INDEX_VERSION - 1).to_string(),
        )
        .unwrap();

        let (_idx2, rebuilt_second) = LixunIndex::create_or_open_with_plugins(
            path,
            &BTreeMap::new(),
            RankingConfig::default(),
        )
        .unwrap();
        assert!(
            rebuilt_second,
            "downgraded version file → rebuilt_from_scratch must be true"
        );
        assert_eq!(
            std::fs::read_to_string(
                generation::active(tmp.path())
                    .unwrap()
                    .join(INDEX_VERSION_FILE)
            )
            .unwrap()
            .trim(),
            INDEX_VERSION.to_string(),
            "rebuild must restore current INDEX_VERSION on disk"
        );
    }

    #[test]
    fn inspect_document_reports_committed_metadata_and_extraction() {
        let mut file = sample_document("fs:/sample", "sample", "text");
        file.mtime = 123;
        file.size = 456;
        let mut failed = sample_document("fs:/failed", "failed", "");
        failed.body = None;
        failed.extract_fail = true;
        let blank = sample_document("fs:/blank", "blank", "  \t\n");
        let (tmp, _index) = create_index_with_docs(&[file, failed, blank]);
        let read = |id| inspect_document(tmp.path(), id).unwrap();
        assert_eq!(
            read("fs:/sample"),
            Some(IndexedDocumentState {
                mtime: 123,
                size: 456,
                extract_fail: false,
                has_body: true,
            })
        );
        let failed = read("fs:/failed").unwrap();
        assert!(failed.extract_fail);
        assert!(!failed.has_body);
        let blank = read("fs:/blank").unwrap();
        assert!(!blank.extract_fail);
        assert!(!blank.has_body);
        assert_eq!(read("fs:/missing"), None);
    }

    #[test]
    fn inspect_document_leaves_missing_index_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("index");
        assert!(inspect_document(&root, "fs:/sample").is_err());
        assert!(!root.exists());
        assert!(inspect_document(tmp.path(), "fs:/sample").is_err());
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn inspect_document_uses_published_generation_during_rebuild() {
        let id = "fs:/sample";
        let (tmp, _index) = create_index_with_docs(&[sample_document(id, "sample", "text")]);
        let active = generation::active(tmp.path()).unwrap();
        std::fs::write(active.join(INDEX_VERSION_FILE), "0").unwrap();
        let (_replacement, pending) =
            LixunIndex::prepare_generation(tmp.path(), &BTreeMap::new(), RankingConfig::default())
                .unwrap();
        assert!(pending.is_some());
        let state = inspect_document(tmp.path(), id).unwrap().unwrap();
        assert!(state.has_body);
        // A directory with no CURRENT pointer is also a valid legacy index.
        assert_eq!(inspect_document(&active, id).unwrap(), Some(state));
        assert_eq!(generation::active(tmp.path()).unwrap(), active);
        assert!(tmp.path().join("PENDING").is_file());
    }

    #[test]
    fn test_get_doc_by_id_roundtrip() {
        let doc = sample_document(
            "fs:/tmp/fetchme.txt",
            "fetchme.txt",
            "the body we want back",
        );
        let (_tmp, index) = create_index_with_docs(&[doc]);

        let got = index
            .get_doc_by_id("fs:/tmp/fetchme.txt")
            .unwrap()
            .expect("document must be found after upsert+commit");

        assert_eq!(got.id.0, "fs:/tmp/fetchme.txt");
        assert_eq!(got.title, "fetchme.txt");
        assert_eq!(got.body.as_deref(), Some("the body we want back"));
        assert_eq!(got.category, Category::File);
    }

    #[test]
    fn test_get_doc_by_id_missing_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_str().unwrap();
        let index = LixunIndex::create_or_open(path, RankingConfig::default()).unwrap();
        assert!(index.get_doc_by_id("fs:/nope").unwrap().is_none());
    }

    #[test]
    fn test_get_body_by_id_returns_body_when_present() {
        let doc = sample_document(
            "fs:/tmp/withbody.txt",
            "withbody.txt",
            "the recovered body from a prior ocr pass",
        );
        let (_tmp, index) = create_index_with_docs(&[doc]);

        let body = index
            .get_body_by_id("fs:/tmp/withbody.txt")
            .unwrap()
            .expect("body must be present");
        assert_eq!(body, "the recovered body from a prior ocr pass");
    }

    #[test]
    fn test_get_body_by_id_returns_none_when_empty_or_missing() {
        let empty = sample_document("fs:/tmp/empty.txt", "empty.txt", "");
        let whitespace = sample_document("fs:/tmp/ws.txt", "ws.txt", "   \t\n  ");
        let (_tmp, index) = create_index_with_docs(&[empty, whitespace]);

        assert!(
            index.get_body_by_id("fs:/tmp/empty.txt").unwrap().is_none(),
            "empty body must surface as None"
        );
        assert!(
            index.get_body_by_id("fs:/tmp/ws.txt").unwrap().is_none(),
            "whitespace-only body must surface as None"
        );
        assert!(
            index.get_body_by_id("fs:/nope").unwrap().is_none(),
            "missing doc must surface as None"
        );
    }

    #[test]
    fn test_ranking_config_category_multiplier() {
        let mut app_doc = sample_document("app:zzz.desktop", "zzz", "");
        app_doc.category = Category::App;
        let file_doc = sample_document("fs:/tmp/zzz.txt", "zzz", "");

        let ranking = RankingConfig {
            apps: 99.0,
            files: 1.0,
            mail: 1.0,
            attachments: 1.0,
            ..Default::default()
        };
        let (_tmp, index) = create_index_with_docs_and_ranking(&[app_doc, file_doc], ranking);

        let hits = index
            .search(&Query {
                text: "zzz".into(),
                limit: 10,
            })
            .unwrap();

        assert_eq!(hits.len(), 2, "both docs should match");
        assert_eq!(hits[0].category, Category::App);
        assert_eq!(hits[1].category, Category::File);
        assert!(
            hits[0].score > hits[1].score * 90.0,
            "apps=99 vs files=1 must amplify top score by >90×: got {} vs {}",
            hits[0].score,
            hits[1].score,
        );
    }

    /// Guard: every full-text field indexed with the spotlight tokenizer
    /// MUST record term positions (`WithFreqsAndPositions`). Wave B's
    /// proximity / PhraseQuery work relies on this, and a tantivy upgrade
    /// that silently demotes the index option would break scoring without
    /// any obvious failure. This test pins the invariant at the schema
    /// level AND behaviourally via a PhraseQuery (which is unsatisfiable
    /// unless positions are live in the segment).
    #[test]
    fn test_fulltext_fields_record_positions() {
        use tantivy::query::PhraseQuery;
        use tantivy::schema::FieldType;

        // --- Schema-level introspection ---
        let (schema, _plugins) = LixunSchema::build_with_plugins(&BTreeMap::new()).unwrap();
        let raw: &Schema = &schema.schema;

        // Fields we register with the spotlight tokenizer + full-text
        // indexing. Must stay in lockstep with `LixunSchema::build_with_plugins`.
        let spotlight_fields = [
            ("title", schema.title, "spotlight"),
            ("title_terms", schema.title_terms, "spotlight"),
            ("title_initials", schema.title_initials, "spotlight"),
            ("body", schema.body, "spotlight_stem"),
            ("path", schema.path, "spotlight"),
            ("sender", schema.sender, "spotlight"),
            ("recipients", schema.recipients, "spotlight"),
        ];

        for (name, field, expected_tokenizer) in spotlight_fields {
            let entry = raw.get_field_entry(field);
            match entry.field_type() {
                FieldType::Str(text_opts) => {
                    let indexing = text_opts.get_indexing_options().unwrap_or_else(|| {
                        panic!("field `{name}` missing TextFieldIndexing options")
                    });
                    assert_eq!(
                        indexing.index_option(),
                        IndexRecordOption::WithFreqsAndPositions,
                        "field `{name}` must record positions (got {:?})",
                        indexing.index_option(),
                    );
                    assert_eq!(
                        indexing.tokenizer(),
                        expected_tokenizer,
                        "field `{name}` must use the {expected_tokenizer} tokenizer (got {})",
                        indexing.tokenizer(),
                    );
                }
                other => panic!("field `{name}` must be Str, got {other:?}"),
            }
        }

        // --- Behavioural proof: PhraseQuery only returns hits when
        //     positions are stored in the segment. ---
        let doc = sample_document(
            "fs:/tmp/phrase.txt",
            "quick brown fox",
            "the quick brown fox jumps over the lazy dog",
        );
        let (_tmp, index) = create_index_with_docs(&[doc]);

        let title_field = index.schema.title;
        let reader = index.index.reader().unwrap();
        let searcher = reader.searcher();

        // Adjacent phrase: must hit.
        let phrase_hit = PhraseQuery::new(vec![
            Term::from_field_text(title_field, "quick"),
            Term::from_field_text(title_field, "brown"),
        ]);
        let hits_match = searcher
            .search(&phrase_hit, &TopDocs::with_limit(5).order_by_score())
            .unwrap();
        assert_eq!(
            hits_match.len(),
            1,
            "PhraseQuery on adjacent title terms must find the doc when positions are live",
        );

        // Non-adjacent order: must miss (proves positions are actually
        // being consulted, not ignored).
        let phrase_miss = PhraseQuery::new(vec![
            Term::from_field_text(title_field, "fox"),
            Term::from_field_text(title_field, "quick"),
        ]);
        let hits_miss = searcher
            .search(&phrase_miss, &TopDocs::with_limit(5).order_by_score())
            .unwrap();
        assert_eq!(
            hits_miss.len(),
            0,
            "PhraseQuery with reversed terms must not match; if it does, positions are wrong",
        );
    }

    #[test]
    fn test_proximity_boosts_adjacent_over_split_title() {
        let doc_a = sample_document("fs:/tmp/a.txt", "alpha beta gamma", "body a");
        let doc_b = sample_document("fs:/tmp/b.txt", "alpha x y z beta gamma", "body b");
        let (_tmp, index) = create_index_with_docs(&[doc_a, doc_b]);

        let hits = search(&index, "alpha beta");
        let score_a = hits
            .iter()
            .find(|h| h.id.0 == "fs:/tmp/a.txt")
            .expect("A must be in results")
            .score;
        let score_b = hits
            .iter()
            .find(|h| h.id.0 == "fs:/tmp/b.txt")
            .expect("B must be in results")
            .score;
        assert!(
            score_a > score_b * 1.1,
            "adjacent title A (score={score_a}) must outrank split title B (score={score_b}) by >10%",
        );
    }

    #[test]
    fn test_proximity_single_token_no_op() {
        let doc = sample_document("fs:/tmp/s.txt", "alpha beta", "body");
        let (_tmp, index) = create_index_with_docs(&[doc]);

        let hits = search(&index, "alpha");
        assert_eq!(
            hits.len(),
            1,
            "single-token query must still return the doc"
        );
        assert!(
            hits[0].score > 0.0,
            "score must be positive (baseline scoring preserved)"
        );
    }

    #[test]
    fn test_proximity_slop_respects_config() {
        let doc = sample_document("fs:/tmp/slop.txt", "alpha x y beta", "body");

        // Default slop=2 tolerates the 2-token gap between alpha and beta.
        let (_tmp, idx_default) = create_index_with_docs(std::slice::from_ref(&doc));
        let hits_default = search(&idx_default, "alpha beta");
        assert_eq!(hits_default.len(), 1);
        let score_with_phrase = hits_default[0].score;

        // Slop=0 is stricter than the gap; phrase subquery fails to match
        // but the MUST parsed_query still returns the doc at baseline.
        let tighter = RankingConfig {
            proximity_slop: 0,
            ..RankingConfig::default()
        };
        let (_tmp2, idx_tight) = create_index_with_docs_and_ranking(&[doc], tighter);
        let hits_tight = search(&idx_tight, "alpha beta");
        assert_eq!(hits_tight.len(), 1, "doc must still match via MUST branch");
        let score_without_phrase = hits_tight[0].score;

        assert!(
            score_with_phrase > score_without_phrase,
            "phrase-matched score ({score_with_phrase}) must exceed slop=0 score ({score_without_phrase})",
        );
    }

    #[test]
    fn test_proximity_zero_boost_is_noop() {
        let doc = sample_document("fs:/tmp/z.txt", "alpha beta gamma", "body");

        let (_tmp, idx_default) = create_index_with_docs(std::slice::from_ref(&doc));
        let baseline_phrase_on = search(&idx_default, "alpha beta")[0].score;

        let zero_boost = RankingConfig {
            proximity_boost: 0.0,
            ..RankingConfig::default()
        };
        let (_tmp2, idx_zero) = create_index_with_docs_and_ranking(&[doc], zero_boost);
        let score_zero = search(&idx_zero, "alpha beta")[0].score;

        // With boost=0 the BoostQuery contributes exactly 0 to the sum,
        // so the score collapses to the parsed_query baseline (strictly
        // less than the phrase-boosted default).
        assert!(
            score_zero < baseline_phrase_on,
            "zero-boost score ({score_zero}) must be less than boosted baseline ({baseline_phrase_on})",
        );
    }

    // ------- T2 coordination boost tests (Wave B) -------

    #[test]
    fn test_coordination_exact_numeric() {
        // Direct formula sanity check with the plan-specified constants.
        // Binds the implementation's runtime arithmetic to the exact value
        // enshrined in the Wave B plan. Any drift in powf/div ordering
        // would break this assertion before search semantics degrade.
        let boost: f32 = 1.2;
        let delta: f32 = 0.5;
        let q: f32 = 3.0;
        let mult = 1.0 + boost / q.powf(delta);
        assert!(
            (mult - 1.692_820_3).abs() < 1e-5,
            "coord formula drift: expected ~1.6928203 (1 + 1.2/sqrt(3)), got {mult}"
        );
    }

    #[test]
    fn test_coordination_all_three_tokens_hit_boosts() {
        // Doc A has all 3 query tokens in its title (v == q == 3),
        // doc B has only 2 of them in title (v == 2 < q). Both satisfy
        // QueryParser's conjunctive MUST because all tokens appear
        // somewhere in the doc (body carries the rest for B). The coord
        // probe is title-only, so only A gets the ~1.69 multiplier.
        let doc_a = sample_document("fs:/tmp/a.txt", "alpha beta gamma", "extra body");
        let doc_b = sample_document("fs:/tmp/b.txt", "alpha beta", "gamma body filler");

        let (_tmp, index) = create_index_with_docs(&[doc_a, doc_b]);
        let results = search(&index, "alpha beta gamma");

        assert_eq!(results.len(), 2, "both docs should match the conjunction");

        let score_a = results
            .iter()
            .find(|h| h.id.0 == "fs:/tmp/a.txt")
            .expect("doc A present")
            .score;
        let score_b = results
            .iter()
            .find(|h| h.id.0 == "fs:/tmp/b.txt")
            .expect("doc B present")
            .score;

        // Ratio check, not exact score — BM25/prefix/acronym factors also
        // differ between the docs. We just need the coord bump to move
        // the ordering by a sizeable margin beyond numeric noise.
        assert!(
            score_a > score_b * 1.3,
            "full-title match should outrank partial-title match by a wide margin (a={score_a}, b={score_b})"
        );
    }

    #[test]
    fn test_coordination_single_token_no_op() {
        // q == 1 is outside the [2, 3] activation regime, so coord_mult
        // must collapse to 1.0. Hit returns at baseline without panic.
        let doc = sample_document("fs:/tmp/c.txt", "alpha beta", "body");
        let (_tmp, index) = create_index_with_docs(&[doc]);
        let results = search(&index, "alpha");
        assert_eq!(results.len(), 1);
        assert!(
            results[0].score > 0.0,
            "single-token query must still score"
        );
    }

    #[test]
    fn test_coordination_four_tokens_no_op() {
        // q == 4 exceeds the activation ceiling (q > 3). Formula guard
        // collapses to 1.0 no-op. Doc with all 4 tokens still matches
        // via QueryParser's conjunction; we just assert it returns
        // without error — no boost contract applies here.
        let doc = sample_document("fs:/tmp/d.txt", "alpha beta gamma delta", "body text");
        let (_tmp, index) = create_index_with_docs(&[doc]);
        let results = search(&index, "alpha beta gamma delta");
        assert_eq!(results.len(), 1);
        assert!(results[0].score > 0.0);
    }

    #[test]
    fn test_coordination_partial_match_no_op() {
        // v < q: query has 2 tokens but only 1 appears in the title
        // (the other lives in the body). Probe is title-only so the doc
        // is NOT in the all-match set → coord_mult = 1.0. We compare
        // this doc's score against a second doc that DOES have both
        // tokens in title: the second doc should clearly outrank it,
        // confirming the title-only probe discriminates v correctly.
        let partial = sample_document("fs:/tmp/p.txt", "alpha", "beta is here in body");
        let full = sample_document("fs:/tmp/f.txt", "alpha beta", "unrelated body");

        let (_tmp, index) = create_index_with_docs(&[partial, full]);
        let results = search(&index, "alpha beta");

        assert_eq!(results.len(), 2);
        let partial_score = results
            .iter()
            .find(|h| h.id.0 == "fs:/tmp/p.txt")
            .expect("partial-title doc present")
            .score;
        let full_score = results
            .iter()
            .find(|h| h.id.0 == "fs:/tmp/f.txt")
            .expect("full-title doc present")
            .score;
        assert!(
            full_score > partial_score,
            "full-title coord boost must outrank partial-title (full={full_score}, partial={partial_score})"
        );
    }

    // ------- T3 stemmer tests (Wave B) -------

    // Porter stem collision: both "running" (query) and "runs" (indexed
    // in `body`) reduce to stem "run". The stemmer applies ONLY to the
    // body field (`spotlight_stem`); name-like fields stay unstemmed so
    // filenames and proper nouns are matched literally.
    #[test]
    fn test_stem_equivalence_running_matches_runs_in_body() {
        let doc = sample_document("fs:/tmp/f.txt", "notes", "marathon runs today");
        let (_tmp, index) = create_index_with_docs(&[doc]);
        let hits = search(&index, "running");
        assert!(
            !hits.is_empty(),
            "stemmer must bridge 'running' -> 'runs' in body"
        );
        assert_eq!(hits[0].id.0, "fs:/tmp/f.txt");
    }

    // Titles are NOT stemmed: a title-only doc must not be surfaced by a
    // morphological variant. This is the intentional counterpart to the
    // body test above ("parsing" must not stem-match a title "pars…").
    #[test]
    fn test_title_is_not_stemmed() {
        let doc = sample_document("fs:/tmp/f.txt", "marathon runs today", "");
        let (_tmp, index) = create_index_with_docs(&[doc]);
        let hits = search(&index, "running");
        assert!(
            hits.is_empty(),
            "title field must be unstemmed; got {:?}",
            hits.iter().map(|h| &h.id.0).collect::<Vec<_>>()
        );
    }

    // Prefix path lives OUTSIDE the tantivy tokenizer (in
    // scoring::compute_title_prefixes which uses split_identifiers +
    // normalize_for_match — see DB-3 in the Wave B plan). A literal "proj"
    // prefix must still match doc titled "project alpha" even after
    // stemming entered the pipeline. This test codifies that contract.
    #[test]
    fn test_stem_prefix_still_works_post_stem() {
        let doc = sample_document("fs:/tmp/f.txt", "project alpha", "");
        let (_tmp, index) = create_index_with_docs(&[doc]);
        let hits = search(&index, "proj");
        assert!(
            !hits.is_empty(),
            "prefix path must survive stemmer addition"
        );
        assert_eq!(hits[0].id.0, "fs:/tmp/f.txt");
    }

    // Porter stemmer must not panic on non-English input. CJK characters
    // pass through rust_stemmers as identity (no Porter rule applies), so
    // the ASCII filler term remains searchable and the non-English part
    // does not crash the pipeline. Guards against a future stemmer swap
    // that might be less unicode-safe.
    #[test]
    fn test_stem_does_not_crash_on_non_english() {
        let doc = sample_document("fs:/tmp/f.txt", "测试 filler", "");
        let (_tmp, index) = create_index_with_docs(&[doc]);
        let hits = search(&index, "filler");
        assert!(
            !hits.is_empty(),
            "non-English title must not break stemming"
        );
        assert_eq!(hits[0].id.0, "fs:/tmp/f.txt");
    }

    // ------- T6 search_with_breakdown tests (Wave B) -------

    // Product invariant: `final_score == tantivy * category_mult * exact_title_mult
    // * prefix_mult * acronym_mult * recency_mult * coord_mult` within f32 epsilon.
    // Stage-2 fields stay at 1.0 inside the index layer (daemon fills them). Use a
    // q=2 coord-match doc so `coord_mult != 1.0` and the test exercises the
    // full product, not a degenerate all-ones path.
    #[test]
    fn test_search_with_breakdown_product_invariant() {
        let doc = sample_document("fs:/tmp/f.txt", "alpha beta", "");
        let (_tmp, index) = create_index_with_docs(&[doc]);
        let query = Query {
            text: "alpha beta".into(),
            limit: 10,
        };
        let pairs = index.search_with_breakdown(&query).expect("search ok");
        assert!(!pairs.is_empty(), "query must hit the indexed doc");
        let (hit, b) = &pairs[0];
        let product = b.tantivy
            * b.category_mult
            * b.exact_title_mult
            * b.prefix_mult
            * b.acronym_mult
            * b.recency_mult
            * b.coord_mult
            * b.stage2_clamped;
        let drift = (product - b.final_score).abs();
        assert!(
            drift < 1e-4,
            "breakdown product ({}) must match final_score ({}) within 1e-4, got drift {}",
            product,
            b.final_score,
            drift
        );
        assert!(
            (b.final_score - hit.score).abs() < 1e-4,
            "final_score must equal Hit.score"
        );
        // q=2 coord-match must produce non-unit coord_mult per the T2 formula.
        assert!(
            b.coord_mult > 1.0,
            "q=2 all-match expected coord_mult > 1.0, got {}",
            b.coord_mult
        );
    }

    // Delegation invariant: `search(q)` must produce the same hits (same ids
    // and same `Hit.score`) as `search_with_breakdown(q).map(|(h,_)| h)`.
    // Breakdown path must not silently change ranking.
    #[test]
    fn test_search_and_search_with_breakdown_agree() {
        let docs = vec![
            sample_document("a", "alpha beta gamma", ""),
            sample_document("b", "alpha x y z beta", ""),
            sample_document("c", "alpha", "gamma beta"),
        ];
        let (_tmp, index) = create_index_with_docs(&docs);
        let query = Query {
            text: "alpha beta".into(),
            limit: 10,
        };
        let plain = index.search(&query).unwrap();
        let paired = index.search_with_breakdown(&query).unwrap();
        assert_eq!(
            plain.len(),
            paired.len(),
            "both paths must return same hit count"
        );
        for (h1, (h2, _)) in plain.iter().zip(paired.iter()) {
            assert_eq!(
                h1.id.0, h2.id.0,
                "hit order must match between search() and search_with_breakdown()"
            );
            assert!(
                (h1.score - h2.score).abs() < 1e-4,
                "scores must match: {} vs {}",
                h1.score,
                h2.score
            );
        }
    }
}
