//! Portable terminology dictionaries and deterministic, canonical-only STT hints.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{identifier, require};
use crate::Result;

pub(crate) const MAX_DICTIONARIES: usize = 128;
pub(crate) const MAX_DICTIONARY_TERMS: usize = 1_000;
pub(crate) const MAX_DICTIONARY_JSON_BYTES: usize = 1_048_576;
const KEYTERM_UTF8_BYTE_BUDGET: usize = 400;
const MAX_KEYTERMS: usize = 50;

/// Visibility of a dictionary in the existing profile catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DictionaryScope {
    /// A single shared record that existing profiles may connect independently.
    Common,
    /// A record owned by exactly one existing profile.
    Project,
}

/// A stored term; aliases are metadata and never perform transcript replacement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DictionaryTerm {
    /// Stable term identity, shared definitions must agree on every field.
    pub id: String,
    /// Canonical provider hint, without comma lists or weighted syntax.
    pub canonical: String,
    /// Alternative spellings retained for inspection and export only.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Optional human-readable context.
    #[serde(default)]
    pub description: Option<String>,
    /// Whether this term participates in an effective set.
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    /// Higher values are selected first when a provider budget is reached.
    #[serde(default)]
    pub priority: i32,
}

/// Versioned UTF-8 JSON dictionary, used both by persistence and import/export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Dictionary {
    /// Portable format version, currently the string `1`.
    pub schema_version: String,
    /// Stable dictionary identity.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Optional human-readable description.
    #[serde(default)]
    pub description: Option<String>,
    /// Common or project-owned visibility.
    pub scope: DictionaryScope,
    /// Existing profile identity; absent for common dictionaries.
    #[serde(default)]
    pub project_id: Option<String>,
    /// Monotonically increasing local content revision.
    pub revision: u32,
    /// Stored terms in their user-defined order.
    pub terms: Vec<DictionaryTerm>,
}

/// Metadata identifying an existing launched profile, not a separate project manager.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DictionaryProject {
    /// Stable `profile:<UUID>` supplied by the desktop profile lifecycle.
    pub id: String,
    /// Profile name shown in dependencies and ownership labels.
    pub name: String,
}

/// A connected dictionary revision frozen in a capture configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DictionaryRevision {
    /// Stable dictionary identity.
    pub id: String,
    /// Dictionary display name at configuration assembly time.
    pub name: String,
    /// Exact content revision used during assembly.
    pub revision: u32,
}

/// Origin of a term, including canonical duplicates consolidated into one hint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TermOrigin {
    /// Dictionary containing the definition.
    pub dictionary_id: String,
    /// Dictionary display name.
    pub dictionary_name: String,
    /// Frozen dictionary content revision.
    pub revision: u32,
    /// Original term identity before canonical consolidation.
    pub term_id: String,
}

/// A canonical term with all its effective origins and provider-selection status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveDictionaryTerm {
    /// Deterministically chosen term identity for this canonical spelling.
    pub id: String,
    /// Deterministically chosen canonical provider spelling.
    pub canonical: String,
    /// Stored alternative spellings; never sent as keyterms or used as replacements.
    pub aliases: Vec<String>,
    /// Context of the selected canonical definition.
    pub description: Option<String>,
    /// Selection priority of the selected canonical definition.
    pub priority: i32,
    /// Every enabled definition producing this canonical term.
    pub origins: Vec<TermOrigin>,
    /// Whether this canonical term fits the frozen provider hint budget.
    pub selected: bool,
}

/// A canonical term excluded from the provider request with an explicit reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OmittedDictionaryTerm {
    /// Deterministically chosen term identity.
    pub id: String,
    /// Canonical term not sent to the provider.
    pub canonical: String,
    /// Human-readable limit or conflict reason.
    pub reason: String,
}

/// An immutable, reproducible configuration assembled before capture starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveDictionaryConfig {
    /// Existing profile identity.
    pub project_id: String,
    /// Connected dictionary identities and revisions in stable identity order.
    pub dictionaries: Vec<DictionaryRevision>,
    /// Consolidated enabled canonical terms and every origin.
    pub terms: Vec<EffectiveDictionaryTerm>,
    /// Canonical-only, stable ordered strings sent as repeated `keyterm` parameters.
    pub keyterms: Vec<String>,
    /// Explicit exclusions due to limits or invalid effective definitions.
    pub omitted: Vec<OmittedDictionaryTerm>,
    /// Configuration conflicts; a nonempty list suppresses all provider keyterms.
    pub errors: Vec<String>,
    /// Informational canonical/alias duplicates and conservative budget diagnostics.
    pub warnings: Vec<String>,
    /// Actual UTF-8 bytes of selected canonicals plus one separator between terms.
    pub utf8_bytes: usize,
    /// Conservative local UTF-8 budget, explicitly not a provider token count.
    pub utf8_byte_budget: usize,
    /// Maximum selected canonical count under the local policy.
    pub max_keyterms: usize,
    /// Deterministic `uuid-v5:<UUID>` content fingerprint, not a cryptographic audit hash.
    pub hash: String,
}

/// Validation-only import result; preview never writes to SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DictionaryImportPreview {
    /// Parsed and validated candidate, if possible.
    pub dictionary: Option<Dictionary>,
    /// Current local revision requiring an explicit replacement decision.
    pub existing_revision: Option<u32>,
    /// Whether content/scope/conflict validation passed; replacement still requires CAS.
    pub can_import: bool,
    /// File, schema, scope and content validation failures.
    pub errors: Vec<String>,
    /// Conflicting term definitions against effective project configuration.
    pub conflicts: Vec<String>,
}

impl DictionaryTerm {
    /// Validates bounded canonical hints, IDs, stored aliases and descriptive fields.
    pub fn validate(&self) -> Result<()> {
        stable_identifier(&self.id, "term id")?;
        plain_text(&self.canonical, "canonical term", 256)?;
        require(
            !self.canonical.contains([',', ';', ':']),
            "canonical term must be plain text without comma, semicolon or colon",
        )?;
        require(self.aliases.len() <= 32, "term supports at most 32 aliases")?;
        let mut aliases = BTreeSet::new();
        for alias in &self.aliases {
            plain_text(alias, "term alias", 256)?;
            require(
                aliases.insert(normalized_canonical(alias)),
                "term aliases must not contain repeated normalized spellings",
            )?;
        }
        description(self.description.as_deref())?;
        require(
            (-1_000..=1_000).contains(&self.priority),
            "term priority must be between -1000 and 1000",
        )
    }
}

impl Dictionary {
    /// Checks the portable schema, scope relationship and bounded term content.
    pub fn validate(&self) -> Result<()> {
        require(
            self.schema_version == "1",
            "unsupported dictionary schemaVersion; expected string 1",
        )?;
        stable_identifier(&self.id, "dictionary id")?;
        plain_text(&self.name, "dictionary name", 160)?;
        description(self.description.as_deref())?;
        require(self.revision > 0, "dictionary revision must be positive")?;
        match self.scope {
            DictionaryScope::Common => require(
                self.project_id.is_none(),
                "common dictionary must not have projectId",
            )?,
            DictionaryScope::Project => stable_identifier(
                self.project_id.as_deref().ok_or_else(|| {
                    crate::CoreError::Validation("project dictionary requires projectId".into())
                })?,
                "dictionary project id",
            )?,
        }
        require(
            self.terms.len() <= MAX_DICTIONARY_TERMS,
            "dictionary supports at most 1000 terms",
        )?;
        let mut definitions: BTreeMap<&str, &DictionaryTerm> = BTreeMap::new();
        for term in &self.terms {
            term.validate()?;
            if let Some(previous) = definitions.insert(&term.id, term) {
                require(
                    previous == term,
                    &format!("conflicting definitions for term id {}", term.id),
                )?;
            }
        }
        require(
            serde_json::to_vec(self)?.len() <= MAX_DICTIONARY_JSON_BYTES,
            "dictionary JSON exceeds 1 MiB",
        )
    }
}

impl EffectiveDictionaryConfig {
    pub(crate) fn validate_manifest(&self) -> Result<()> {
        stable_identifier(&self.project_id, "dictionary project id")?;
        require(
            self.errors.is_empty() || self.keyterms.is_empty(),
            "conflicted configuration must not contain provider keyterms",
        )?;
        require(
            self.utf8_byte_budget == KEYTERM_UTF8_BYTE_BUDGET && self.max_keyterms == MAX_KEYTERMS,
            "unsupported dictionary budget policy",
        )?;
        require(
            self.keyterms.len() <= MAX_KEYTERMS && self.utf8_bytes <= KEYTERM_UTF8_BYTE_BUDGET,
            "dictionary configuration exceeds local provider hint budget",
        )?;
        let actual_bytes = self.keyterms.iter().map(String::len).sum::<usize>()
            + self.keyterms.len().saturating_sub(1);
        require(
            actual_bytes == self.utf8_bytes,
            "dictionary configuration byte accounting does not match hints",
        )?;
        require(
            self.hash == config_fingerprint(self)?,
            "dictionary configuration fingerprint does not match content",
        )
    }
}

/// Loads the bundled common corpus. Upgrades preserve user edits and never activate packs.
pub fn default_dictionaries() -> Result<Vec<Dictionary>> {
    [
        include_str!("../../dictionaries/common.it-general.json"),
        include_str!("../../dictionaries/common.ai-foundations.json"),
        include_str!("../../dictionaries/common.ai-llm.json"),
        include_str!("../../dictionaries/common.ai-engineering.json"),
        include_str!("../../dictionaries/common.ai-agents.json"),
        include_str!("../../dictionaries/common.ai-general.json"),
        include_str!("../../dictionaries/common.programming-languages.json"),
        include_str!("../../dictionaries/common.it-architecture.json"),
        include_str!("../../dictionaries/common.it-databases.json"),
        include_str!("../../dictionaries/common.it-development.json"),
        include_str!("../../dictionaries/common.it-devops.json"),
        include_str!("../../dictionaries/common.it-git.json"),
        include_str!("../../dictionaries/common.it-security.json"),
        include_str!("../../dictionaries/common.it-slang-ru.json"),
        include_str!("../../dictionaries/common.it-integrations.json"),
        include_str!("../../dictionaries/common.lang-rust.json"),
        include_str!("../../dictionaries/common.lang-python.json"),
        include_str!("../../dictionaries/common.lang-javascript.json"),
        include_str!("../../dictionaries/common.lang-java.json"),
        include_str!("../../dictionaries/common.lang-kotlin.json"),
        include_str!("../../dictionaries/common.frontend-react.json"),
        include_str!("../../dictionaries/common.db-postgresql.json"),
        include_str!("../../dictionaries/common.db-mongodb.json"),
        include_str!("../../dictionaries/common.db-elasticsearch.json"),
        include_str!("../../dictionaries/common.db-clickhouse.json"),
    ]
    .into_iter()
    .map(parse_dictionary_json)
    .collect()
}

/// Snapshot before Russian alias expansion.
pub(crate) fn bundled_v6_dictionaries() -> Result<Vec<Dictionary>> {
    [
        include_str!("../../dictionaries/baselines/v6/common.it-general.json"),
        include_str!("../../dictionaries/baselines/v6/common.ai-foundations.json"),
        include_str!("../../dictionaries/baselines/v6/common.ai-llm.json"),
        include_str!("../../dictionaries/baselines/v6/common.ai-engineering.json"),
        include_str!("../../dictionaries/baselines/v6/common.ai-agents.json"),
        include_str!("../../dictionaries/baselines/v6/common.ai-general.json"),
        include_str!("../../dictionaries/baselines/v6/common.programming-languages.json"),
        include_str!("../../dictionaries/baselines/v6/common.it-architecture.json"),
        include_str!("../../dictionaries/baselines/v6/common.it-databases.json"),
        include_str!("../../dictionaries/baselines/v6/common.it-development.json"),
        include_str!("../../dictionaries/baselines/v6/common.it-devops.json"),
        include_str!("../../dictionaries/baselines/v6/common.it-git.json"),
        include_str!("../../dictionaries/baselines/v6/common.it-security.json"),
        include_str!("../../dictionaries/baselines/v6/common.it-slang-ru.json"),
        include_str!("../../dictionaries/baselines/v6/common.it-integrations.json"),
        include_str!("../../dictionaries/baselines/v6/common.lang-rust.json"),
        include_str!("../../dictionaries/baselines/v6/common.lang-python.json"),
        include_str!("../../dictionaries/baselines/v6/common.lang-javascript.json"),
        include_str!("../../dictionaries/baselines/v6/common.lang-java.json"),
        include_str!("../../dictionaries/baselines/v6/common.lang-kotlin.json"),
        include_str!("../../dictionaries/baselines/v6/common.frontend-react.json"),
        include_str!("../../dictionaries/baselines/v6/common.db-postgresql.json"),
        include_str!("../../dictionaries/baselines/v6/common.db-mongodb.json"),
        include_str!("../../dictionaries/baselines/v6/common.db-elasticsearch.json"),
        include_str!("../../dictionaries/baselines/v6/common.db-clickhouse.json"),
    ]
    .into_iter()
    .map(parse_dictionary_json)
    .collect()
}

/// Exact v5 corpus is retained to distinguish shipped updates from user edits.
pub(crate) fn bundled_v5_dictionaries() -> Result<Vec<Dictionary>> {
    [
        include_str!("../../dictionaries/baselines/v5/common.it-general.json"),
        include_str!("../../dictionaries/baselines/v5/common.ai-foundations.json"),
        include_str!("../../dictionaries/baselines/v5/common.ai-llm.json"),
        include_str!("../../dictionaries/baselines/v5/common.ai-engineering.json"),
        include_str!("../../dictionaries/baselines/v5/common.it-architecture.json"),
        include_str!("../../dictionaries/baselines/v5/common.it-databases.json"),
        include_str!("../../dictionaries/baselines/v5/common.it-development.json"),
        include_str!("../../dictionaries/baselines/v5/common.it-devops.json"),
        include_str!("../../dictionaries/baselines/v5/common.it-git.json"),
        include_str!("../../dictionaries/baselines/v5/common.it-security.json"),
        include_str!("../../dictionaries/baselines/v5/common.it-slang-ru.json"),
        include_str!("../../dictionaries/baselines/v5/common.it-integrations.json"),
        include_str!("../../dictionaries/baselines/v5/common.lang-rust.json"),
        include_str!("../../dictionaries/baselines/v5/common.lang-python.json"),
        include_str!("../../dictionaries/baselines/v5/common.lang-javascript.json"),
        include_str!("../../dictionaries/baselines/v5/common.lang-java.json"),
        include_str!("../../dictionaries/baselines/v5/common.lang-kotlin.json"),
        include_str!("../../dictionaries/baselines/v5/common.frontend-react.json"),
        include_str!("../../dictionaries/baselines/v5/common.db-postgresql.json"),
        include_str!("../../dictionaries/baselines/v5/common.db-mongodb.json"),
        include_str!("../../dictionaries/baselines/v5/common.db-elasticsearch.json"),
        include_str!("../../dictionaries/baselines/v5/common.db-clickhouse.json"),
    ]
    .into_iter()
    .map(parse_dictionary_json)
    .collect()
}

/// Exact v4 corpus is retained to distinguish shipped updates from user edits.
pub(crate) fn bundled_v4_dictionaries() -> Result<Vec<Dictionary>> {
    [
        include_str!("../../dictionaries/baselines/v4/common.it-general.json"),
        include_str!("../../dictionaries/baselines/v4/common.ai-foundations.json"),
        include_str!("../../dictionaries/baselines/v4/common.ai-llm.json"),
        include_str!("../../dictionaries/baselines/v4/common.ai-engineering.json"),
        include_str!("../../dictionaries/baselines/v4/common.it-architecture.json"),
        include_str!("../../dictionaries/baselines/v4/common.it-databases.json"),
        include_str!("../../dictionaries/baselines/v4/common.it-development.json"),
        include_str!("../../dictionaries/baselines/v4/common.it-devops.json"),
        include_str!("../../dictionaries/baselines/v4/common.it-git.json"),
        include_str!("../../dictionaries/baselines/v4/common.it-security.json"),
        include_str!("../../dictionaries/baselines/v4/common.it-slang-ru.json"),
        include_str!("../../dictionaries/baselines/v4/common.it-integrations.json"),
        include_str!("../../dictionaries/baselines/v4/common.lang-rust.json"),
        include_str!("../../dictionaries/baselines/v4/common.lang-python.json"),
        include_str!("../../dictionaries/baselines/v4/common.lang-javascript.json"),
        include_str!("../../dictionaries/baselines/v4/common.lang-java.json"),
        include_str!("../../dictionaries/baselines/v4/common.lang-kotlin.json"),
        include_str!("../../dictionaries/baselines/v4/common.frontend-react.json"),
        include_str!("../../dictionaries/baselines/v4/common.db-postgresql.json"),
        include_str!("../../dictionaries/baselines/v4/common.db-mongodb.json"),
        include_str!("../../dictionaries/baselines/v4/common.db-elasticsearch.json"),
        include_str!("../../dictionaries/baselines/v4/common.db-clickhouse.json"),
    ]
    .into_iter()
    .map(parse_dictionary_json)
    .collect()
}

/// Exact v3 corpus is retained to distinguish shipped updates from user edits.
pub(crate) fn bundled_v3_dictionaries() -> Result<Vec<Dictionary>> {
    [
        include_str!("../../dictionaries/baselines/v3/common.it-general.json"),
        include_str!("../../dictionaries/baselines/v3/common.ai-foundations.json"),
        include_str!("../../dictionaries/baselines/v3/common.ai-llm.json"),
        include_str!("../../dictionaries/baselines/v3/common.ai-engineering.json"),
        include_str!("../../dictionaries/baselines/v3/common.it-architecture.json"),
        include_str!("../../dictionaries/baselines/v3/common.it-databases.json"),
        include_str!("../../dictionaries/baselines/v3/common.it-development.json"),
        include_str!("../../dictionaries/baselines/v3/common.it-devops.json"),
        include_str!("../../dictionaries/baselines/v3/common.it-git.json"),
        include_str!("../../dictionaries/baselines/v3/common.it-security.json"),
        include_str!("../../dictionaries/baselines/v3/common.it-slang-ru.json"),
        include_str!("../../dictionaries/baselines/v3/common.it-integrations.json"),
        include_str!("../../dictionaries/baselines/v3/common.lang-rust.json"),
        include_str!("../../dictionaries/baselines/v3/common.lang-python.json"),
        include_str!("../../dictionaries/baselines/v3/common.lang-javascript.json"),
        include_str!("../../dictionaries/baselines/v3/common.lang-java.json"),
        include_str!("../../dictionaries/baselines/v3/common.lang-kotlin.json"),
        include_str!("../../dictionaries/baselines/v3/common.frontend-react.json"),
        include_str!("../../dictionaries/baselines/v3/common.db-postgresql.json"),
        include_str!("../../dictionaries/baselines/v3/common.db-mongodb.json"),
        include_str!("../../dictionaries/baselines/v3/common.db-elasticsearch.json"),
        include_str!("../../dictionaries/baselines/v3/common.db-clickhouse.json"),
    ]
    .into_iter()
    .map(parse_dictionary_json)
    .collect()
}

/// Exact shipped v1 definitions are retained solely for safe upgrade comparison.
pub(crate) fn previous_bundled_dictionaries() -> Result<Vec<Dictionary>> {
    [
        include_str!("../../dictionaries/baselines/v1/common.it-general.json"),
        include_str!("../../dictionaries/baselines/v1/common.ai-foundations.json"),
        include_str!("../../dictionaries/baselines/v1/common.ai-llm.json"),
        include_str!("../../dictionaries/baselines/v1/common.ai-engineering.json"),
    ]
    .into_iter()
    .map(parse_dictionary_json)
    .collect()
}

/// Exact v2 corpus is retained to distinguish old edits/deletions from new v3 IDs.
pub(crate) fn bundled_v2_dictionaries() -> Result<Vec<Dictionary>> {
    [
        include_str!("../../dictionaries/baselines/v2/common.it-general.json"),
        include_str!("../../dictionaries/baselines/v2/common.ai-foundations.json"),
        include_str!("../../dictionaries/baselines/v2/common.ai-llm.json"),
        include_str!("../../dictionaries/baselines/v2/common.ai-engineering.json"),
        include_str!("../../dictionaries/baselines/v2/common.it-architecture.json"),
        include_str!("../../dictionaries/baselines/v2/common.it-databases.json"),
        include_str!("../../dictionaries/baselines/v2/common.it-development.json"),
        include_str!("../../dictionaries/baselines/v2/common.it-devops.json"),
        include_str!("../../dictionaries/baselines/v2/common.it-git.json"),
        include_str!("../../dictionaries/baselines/v2/common.it-security.json"),
        include_str!("../../dictionaries/baselines/v2/common.it-slang-ru.json"),
    ]
    .into_iter()
    .map(parse_dictionary_json)
    .collect()
}

/// Assembles stable canonical-only hints, retaining origins and visible diagnostics.
///
/// The conservative local limit is 400 UTF-8 bytes including single separators and
/// 50 terms. It is deliberately not an estimate of Deepgram's 500-token budget.
/// Conflicting enabled definitions under one term ID suppress all hints while
/// retaining diagnostic terms. The desktop chooses how to surface or block conflicts.
pub fn assemble_dictionary_config(
    project_id: &str,
    dictionaries: &[Dictionary],
) -> Result<EffectiveDictionaryConfig> {
    stable_identifier(project_id, "dictionary project id")?;
    require(
        dictionaries.len() <= MAX_DICTIONARIES,
        "catalog supports at most 128 dictionaries",
    )?;
    let mut unique: BTreeMap<&str, &Dictionary> = BTreeMap::new();
    let mut errors = BTreeSet::new();
    for dictionary in dictionaries {
        dictionary.validate()?;
        if dictionary.scope == DictionaryScope::Project {
            require(
                dictionary.project_id.as_deref() == Some(project_id),
                "project dictionary belongs to another profile",
            )?;
        }
        if let Some(previous) = unique.insert(&dictionary.id, dictionary) {
            if previous != dictionary {
                errors.insert(format!(
                    "conflicting dictionary definitions for id {}",
                    dictionary.id
                ));
            }
        }
    }
    let mut definitions: BTreeMap<&str, (&DictionaryTerm, Vec<TermOrigin>)> = BTreeMap::new();
    let mut all_definitions: BTreeMap<&str, &DictionaryTerm> = BTreeMap::new();
    let mut alias_targets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for dictionary in unique.values() {
        let mut seen = BTreeSet::new();
        for term in &dictionary.terms {
            if !seen.insert(&term.id) {
                continue;
            }
            if let Some(previous) = all_definitions.insert(&term.id, term) {
                if previous != term {
                    errors.insert(format!("conflicting definitions for term id {}", term.id));
                }
            }
            if !term.enabled {
                continue;
            }
            let origin = TermOrigin {
                dictionary_id: dictionary.id.clone(),
                dictionary_name: dictionary.name.clone(),
                revision: dictionary.revision,
                term_id: term.id.clone(),
            };
            if let Some((previous, origins)) = definitions.get_mut(term.id.as_str()) {
                if *previous != term {
                    errors.insert(format!("conflicting definitions for term id {}", term.id));
                }
                origins.push(origin);
            } else {
                definitions.insert(&term.id, (term, vec![origin]));
            }
            for alias in &term.aliases {
                alias_targets
                    .entry(normalized_canonical(alias))
                    .or_default()
                    .insert(normalized_canonical(&term.canonical));
            }
        }
    }
    let mut definitions: Vec<_> = definitions.into_values().collect();
    definitions.sort_by(|(left, _), (right, _)| {
        right
            .priority
            .cmp(&left.priority)
            .then_with(|| left.canonical.cmp(&right.canonical))
            .then_with(|| left.id.cmp(&right.id))
    });
    let mut terms: Vec<EffectiveDictionaryTerm> = Vec::new();
    let mut canonical_positions = BTreeMap::new();
    let mut warnings = Vec::new();
    for (term, origins) in definitions {
        let normalized = normalized_canonical(&term.canonical);
        if let Some(&position) = canonical_positions.get(&normalized) {
            let previous: &mut EffectiveDictionaryTerm = &mut terms[position];
            previous.origins.extend(origins);
            warnings.push(format!(
                "canonical duplicate {} uses spelling {}; every origin is retained",
                term.canonical, previous.canonical
            ));
        } else {
            canonical_positions.insert(normalized, terms.len());
            terms.push(EffectiveDictionaryTerm {
                id: term.id.clone(),
                canonical: term.canonical.clone(),
                aliases: term.aliases.clone(),
                description: term.description.clone(),
                priority: term.priority,
                origins,
                selected: false,
            });
        }
    }
    for term in &mut terms {
        term.origins.sort_by(|left, right| {
            left.dictionary_id
                .cmp(&right.dictionary_id)
                .then_with(|| left.term_id.cmp(&right.term_id))
        });
    }
    for (alias, targets) in alias_targets {
        if targets.len() > 1 {
            warnings.push(format!(
                "ambiguous alias {alias}; aliases are stored without automatic replacement"
            ));
        }
    }
    let mut keyterms = Vec::new();
    let mut omitted = Vec::new();
    let mut utf8_bytes = 0;
    for term in &mut terms {
        let next_bytes = utf8_bytes + usize::from(!keyterms.is_empty()) + term.canonical.len();
        let reason = if !errors.is_empty() {
            Some("effective term definitions conflict")
        } else if keyterms.len() >= MAX_KEYTERMS {
            Some("local maximum of 50 canonical hints reached")
        } else if next_bytes > KEYTERM_UTF8_BYTE_BUDGET {
            Some("local conservative budget of 400 UTF-8 bytes reached; not a token count")
        } else {
            None
        };
        if let Some(reason) = reason {
            omitted.push(OmittedDictionaryTerm {
                id: term.id.clone(),
                canonical: term.canonical.clone(),
                reason: reason.into(),
            });
        } else {
            term.selected = true;
            keyterms.push(term.canonical.clone());
            utf8_bytes = next_bytes;
        }
    }
    if !omitted.is_empty() {
        warnings.push(format!("{} canonical hints selected, {} omitted; local limits 50 terms and 400 UTF-8 bytes (not provider tokens)", keyterms.len(), omitted.len()));
    }
    let mut config = EffectiveDictionaryConfig {
        project_id: project_id.into(),
        dictionaries: unique
            .values()
            .map(|dictionary| DictionaryRevision {
                id: dictionary.id.clone(),
                name: dictionary.name.clone(),
                revision: dictionary.revision,
            })
            .collect(),
        terms,
        keyterms,
        omitted,
        errors: errors.into_iter().collect(),
        warnings,
        utf8_bytes,
        utf8_byte_budget: KEYTERM_UTF8_BYTE_BUDGET,
        max_keyterms: MAX_KEYTERMS,
        hash: String::new(),
    };
    config.hash = config_fingerprint(&config)?;
    Ok(config)
}

pub(crate) fn parse_dictionary_json(json: &str) -> Result<Dictionary> {
    require(
        json.len() <= MAX_DICTIONARY_JSON_BYTES,
        "dictionary import exceeds 1 MiB",
    )?;
    let dictionary: Dictionary =
        serde_json::from_str(json.strip_prefix('\u{feff}').unwrap_or(json))?;
    dictionary.validate()?;
    Ok(dictionary)
}

pub(crate) fn stable_identifier(value: &str, label: &str) -> Result<()> {
    identifier(value, label)?;
    require(
        value.trim() == value && !value.chars().any(char::is_whitespace),
        &format!("{label} must not contain whitespace"),
    )
}

pub(crate) fn plain_text(value: &str, label: &str, max_bytes: usize) -> Result<()> {
    require(
        !value.is_empty()
            && value.trim() == value
            && value.len() <= max_bytes
            && !value.chars().any(char::is_control),
        &format!(
            "{label} must contain 1..{max_bytes} trimmed UTF-8 bytes without control characters"
        ),
    )
}

fn description(value: Option<&str>) -> Result<()> {
    require(
        value.is_none_or(|value| {
            value.len() <= 2_000
                && !value
                    .chars()
                    .any(|character| character.is_control() && character != '\n')
        }),
        "description supports at most 2000 UTF-8 bytes and optional newlines",
    )
}

fn normalized_canonical(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn config_fingerprint(config: &EffectiveDictionaryConfig) -> Result<String> {
    let mut content = serde_json::to_value(config)?;
    if let Some(fields) = content.as_object_mut() {
        fields.remove("hash");
    }
    Ok(format!(
        "uuid-v5:{}",
        Uuid::new_v5(&Uuid::NAMESPACE_OID, &serde_json::to_vec(&content)?)
    ))
}

fn enabled_by_default() -> bool {
    true
}
