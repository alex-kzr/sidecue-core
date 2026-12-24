//! Deterministic, offline reading scripts with frozen dictionary provenance.
//!
//! The bundled starter contains four human-authored contextual scenes per pack.
//! These are prompts to read, never confirmed speech transcripts. Canonical
//! spellings are used verbatim; aliases are not substituted or silently treated
//! as equivalent text. An explicit, bounded expansion offers reusable term-focused
//! scripts and labels their source honestly instead of claiming curated authorship.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::require;
use crate::{
    CoreError, Dictionary, DictionaryTerm, Result, TrainingDictionaryRef, TrainingItemKind,
    TrainingItemSource,
};

/// Recipe version for stable prompt identities and reproducible generation.
pub const TRAINING_PROMPT_GENERATOR_VERSION: u32 = 1;
const MAX_PROMPTS: usize = 500;

/// One unconfirmed reading script, independent from recording or acceptance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeneratedTrainingPrompt {
    /// Stable UUID derived from exact script, source, recipe and frozen provenance.
    pub id: String,
    /// Exact authored text for reading; not a ground-truth transcript.
    pub text: String,
    /// Every source term, including duplicates in distinct selected dictionaries.
    pub dictionary_refs: Vec<TrainingDictionaryRef>,
    /// Human-curated scene or explicitly requested reusable term sentence pattern.
    pub source: TrainingItemSource,
    /// Version of the deterministic recipe that produced this prompt.
    pub generator_version: u32,
    /// Short or long reading passage.
    pub kind: TrainingItemKind,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ScenePack {
    dictionary_id: String,
    scenes: Vec<Scene>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Scene {
    text: String,
    kind: TrainingItemKind,
    canonicals: Vec<String>,
}

fn selected_dictionaries<'a>(
    dictionaries: &'a [Dictionary],
    selected_ids: &[String],
) -> Result<Vec<&'a Dictionary>> {
    require(
        dictionaries.len() <= 128 && !selected_ids.is_empty() && selected_ids.len() <= 128,
        "select 1..128 existing training dictionaries",
    )?;
    let mut catalog = BTreeMap::new();
    for dictionary in dictionaries {
        dictionary.validate()?;
        if let Some(previous) = catalog.insert(dictionary.id.as_str(), dictionary) {
            require(
                previous == dictionary,
                "conflicting training dictionary definitions",
            )?;
        }
    }
    selected_ids
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|id| {
            catalog.get(id).copied().ok_or_else(|| {
                CoreError::Validation("selected training dictionary does not exist".into())
            })
        })
        .collect()
}

fn term_ref(dictionary: &Dictionary, term: &DictionaryTerm) -> TrainingDictionaryRef {
    TrainingDictionaryRef {
        dictionary_id: dictionary.id.clone(),
        name: dictionary.name.clone(),
        revision: dictionary.revision,
        term_id: term.id.clone(),
        canonical: term.canonical.clone(),
        aliases: term.aliases.clone(),
        // The reading script uses a canonical form, not an alias or a transcript replacement.
        alias: None,
    }
}

fn insert_prompt(
    prompts: &mut BTreeMap<String, GeneratedTrainingPrompt>,
    text: &str,
    kind: TrainingItemKind,
    source: TrainingItemSource,
    refs: Vec<TrainingDictionaryRef>,
) -> Result<()> {
    insert_prompt_under_key(prompts, text, text, kind, source, refs)
}

fn insert_prompt_under_key(
    prompts: &mut BTreeMap<String, GeneratedTrainingPrompt>,
    key: &str,
    text: &str,
    kind: TrainingItemKind,
    source: TrainingItemSource,
    refs: Vec<TrainingDictionaryRef>,
) -> Result<()> {
    require(
        !text.trim().is_empty() && text.len() <= 16_384 && !refs.is_empty(),
        "training script needs bounded text and dictionary provenance",
    )?;
    if let Some(previous) = prompts.get_mut(key) {
        for reference in refs {
            if !previous.dictionary_refs.contains(&reference) {
                previous.dictionary_refs.push(reference);
            }
        }
        previous.dictionary_refs.sort_by(|left, right| {
            left.dictionary_id
                .cmp(&right.dictionary_id)
                .then(left.term_id.cmp(&right.term_id))
        });
        return Ok(());
    }
    require(
        prompts.len() < MAX_PROMPTS,
        "training generation exceeds 500 prompts; select fewer dictionaries",
    )?;
    prompts.insert(
        key.to_owned(),
        GeneratedTrainingPrompt {
            id: String::new(),
            text: text.to_owned(),
            dictionary_refs: refs,
            source,
            generator_version: TRAINING_PROMPT_GENERATOR_VERSION,
            kind,
        },
    );
    Ok(())
}

fn finalize_prompts(
    prompts: BTreeMap<String, GeneratedTrainingPrompt>,
) -> Result<Vec<GeneratedTrainingPrompt>> {
    prompts
        .into_values()
        .map(|mut prompt| {
            prompt.dictionary_refs.sort_by(|left, right| {
                left.dictionary_id
                    .cmp(&right.dictionary_id)
                    .then(left.term_id.cmp(&right.term_id))
            });
            // Identity is assigned after dedup has merged every source. A new frozen
            // revision is a new item, rather than a conflict with an existing draft.
            let seed = serde_json::to_vec(&(
                "sidecue:training",
                prompt.generator_version,
                prompt.source,
                &prompt.text,
                &prompt.dictionary_refs,
            ))?;
            prompt.id = Uuid::new_v5(&Uuid::NAMESPACE_URL, &seed).to_string();
            Ok(prompt)
        })
        .collect()
}

fn template_text(canonical: &str, variant: usize) -> (String, TrainingItemKind) {
    match variant % 4 {
        0 => (format!("На встрече уточним значение «{canonical}», чтобы одинаково понимать задачу."), TrainingItemKind::Short),
        1 => (format!("Для «{canonical}» подготовим понятный пример и проверим его вместе с командой."), TrainingItemKind::Short),
        2 => (format!("В учебном примере отдельно разберём «{canonical}». Сначала объясним задачу обычными словами, затем сверим термин с документацией и запишем вопрос, который ещё требует проверки."), TrainingItemKind::Long),
        _ => (format!("Во время ревью обсудим «{canonical}» в контексте нашего проекта. Покажем небольшой воспроизводимый пример, уточним ограничения и договоримся, как проверить ожидаемый результат."), TrainingItemKind::Long),
    }
}

/// Prepares a bounded starter from selected dictionary contents, without I/O or models.
///
/// All 25 current bundled packs produce 100 curated scenes: two short and two long
/// per pack. Modified/disabled terms are never invented: a scene whose canonical
/// references no longer resolve is replaced with an honestly labeled term pattern.
/// Unknown/custom packs use four such patterns, referring to actual enabled terms.
/// Duplicate scripts retain every selected dictionary origin. Caller order and
/// repeated identical selections do not change IDs, text or provenance order.
///
/// # Errors
/// Rejects invalid/conflicting dictionaries, unknown selections, an empty selection
/// or a batch exceeding 500 scripts. This function never reads profile state.
pub fn generate_training_prompts(
    dictionaries: &[Dictionary],
    selected_ids: &[String],
) -> Result<Vec<GeneratedTrainingPrompt>> {
    let selected = selected_dictionaries(dictionaries, selected_ids)?;
    let packs: Vec<ScenePack> =
        serde_json::from_str(include_str!("../../dictionaries/training-scenes-v1.json"))?;
    let mut prompts = BTreeMap::new();
    for dictionary in selected {
        let terms: Vec<_> = dictionary
            .terms
            .iter()
            .filter(|term| term.enabled)
            .collect();
        if terms.is_empty() {
            continue;
        }
        if let Some(pack) = packs
            .iter()
            .find(|pack| pack.dictionary_id == dictionary.id)
        {
            for (variant, scene) in pack.scenes.iter().enumerate() {
                let refs: Option<Vec<_>> = scene
                    .canonicals
                    .iter()
                    .map(|canonical| {
                        dictionary
                            .terms
                            .iter()
                            .find(|term| term.enabled && term.canonical == *canonical)
                            .map(|term| term_ref(dictionary, term))
                    })
                    .collect();
                if let Some(refs) = refs {
                    insert_prompt(
                        &mut prompts,
                        &scene.text,
                        scene.kind,
                        TrainingItemSource::DictionaryCurated,
                        refs,
                    )?;
                } else {
                    let term = terms[variant % terms.len()];
                    let (text, kind) = template_text(&term.canonical, variant);
                    insert_prompt(
                        &mut prompts,
                        &text,
                        kind,
                        TrainingItemSource::DictionaryTermTemplate,
                        vec![term_ref(dictionary, term)],
                    )?;
                }
            }
        } else {
            for variant in 0..4 {
                let term = terms[variant % terms.len()];
                let (text, kind) = template_text(&term.canonical, variant);
                insert_prompt(
                    &mut prompts,
                    &text,
                    kind,
                    TrainingItemSource::DictionaryTermTemplate,
                    vec![term_ref(dictionary, term)],
                )?;
            }
        }
    }
    finalize_prompts(prompts)
}

/// Explicitly expands selected packs into term-focused scripts, capped at 500.
///
/// This is optional reusable-pattern material, not the curated starter. Every
/// enabled canonical definition is represented; aliases remain separate dictionary
/// metadata. Exact duplicate spellings produce one script with multiple origins.
/// A selection with more than 500 distinct scripts fails without a partial batch;
/// the user can select a smaller dictionary subset. No recording/acceptance is implied.
///
/// # Errors
/// Rejects invalid/conflicting dictionaries, missing/empty selections or more than
/// 500 distinct scripts. In particular, all 25 packs require a smaller subset.
pub fn generate_training_term_prompts(
    dictionaries: &[Dictionary],
    selected_ids: &[String],
) -> Result<Vec<GeneratedTrainingPrompt>> {
    let selected = selected_dictionaries(dictionaries, selected_ids)?;
    let mut prompts = BTreeMap::new();
    for dictionary in selected {
        for term in dictionary.terms.iter().filter(|term| term.enabled) {
            // The form, not catalog order or term ID, determines the shared recipe.
            let variant = term.canonical.bytes().map(usize::from).sum::<usize>() % 4;
            let (text, kind) = template_text(&term.canonical, variant);
            insert_prompt(
                &mut prompts,
                &text,
                kind,
                TrainingItemSource::DictionaryTermTemplate,
                vec![term_ref(dictionary, term)],
            )?;
        }
    }
    finalize_prompts(prompts)
}

/// Explicitly prepares pronunciation-variant practice without replacing canonical text.
///
/// One script is prepared for each enabled `(canonical, alias)` pair, capped at
/// 500 items. Its text retains the canonical target spelling, while frozen
/// `dictionary_refs[].alias` identifies the requested pronunciation separately.
/// The UI should display that value as "произнести как …". It does not attest that
/// a speaker used the alias: the actual take and transcript need user confirmation.
///
/// Identical pairs across selected packs merge all origins. Different alternatives
/// remain separate items even if the reading text happens to be identical, and
/// their frozen alias provenance participates in their deterministic UUIDs.
/// Source aliases, including internal spaces, are copied exactly; no alias is
/// inserted into the target text or treated as an automatic transcript correction.
///
/// # Errors
/// Rejects invalid/conflicting dictionaries, missing/empty selections or more than
/// 500 distinct pronunciation pairs, returning no partial batch. Select a smaller
/// dictionary subset if the requested variants exceed the limit.
pub fn generate_training_alias_prompts(
    dictionaries: &[Dictionary],
    selected_ids: &[String],
) -> Result<Vec<GeneratedTrainingPrompt>> {
    let selected = selected_dictionaries(dictionaries, selected_ids)?;
    let mut prompts = BTreeMap::new();
    for dictionary in selected {
        for term in dictionary.terms.iter().filter(|term| term.enabled) {
            for alias in &term.aliases {
                // Alias is a practice instruction, not the target transcript. Use
                // it only to choose a repeatable context and distinguish variants.
                let variant = term
                    .canonical
                    .bytes()
                    .chain(alias.bytes())
                    .map(usize::from)
                    .sum::<usize>()
                    % 4;
                let (text, kind) = template_text(&term.canonical, variant);
                let mut reference = term_ref(dictionary, term);
                reference.alias = Some(alias.clone());
                let key = serde_json::to_string(&(&term.canonical, alias))?;
                insert_prompt_under_key(
                    &mut prompts,
                    &key,
                    &text,
                    kind,
                    TrainingItemSource::DictionaryTermTemplate,
                    vec![reference],
                )?;
            }
        }
    }
    finalize_prompts(prompts)
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::unwrap_used,
        reason = "Synthetic bundled fixtures fail immediately"
    )]

    use super::*;
    use crate::default_dictionaries;

    fn fixtures() -> (Vec<Dictionary>, Vec<String>) {
        let dictionaries = default_dictionaries().unwrap();
        let ids = dictionaries
            .iter()
            .map(|dictionary| dictionary.id.clone())
            .collect();
        (dictionaries, ids)
    }

    fn check_refs(prompts: &[GeneratedTrainingPrompt], dictionaries: &[Dictionary]) {
        for prompt in prompts {
            assert_eq!(prompt.generator_version, 1);
            assert!(Uuid::parse_str(&prompt.id).is_ok());
            assert!(
                prompt
                    .text
                    .chars()
                    .filter(|ch| matches!(ch, 'А'..='я' | 'Ё' | 'ё'))
                    .count()
                    >= 20
            );
            assert!(prompt.text.split_whitespace().count() >= 7);
            assert!(prompt.text.ends_with('.'));
            assert!(
                prompt.text.matches(',').count() <= 7,
                "script is not a bare term list"
            );
            assert!(!prompt.dictionary_refs.is_empty());
            for reference in &prompt.dictionary_refs {
                let dictionary = dictionaries
                    .iter()
                    .find(|dictionary| dictionary.id == reference.dictionary_id)
                    .unwrap();
                let term = dictionary
                    .terms
                    .iter()
                    .find(|term| term.id == reference.term_id)
                    .unwrap();
                assert_eq!(reference.name, dictionary.name);
                assert_eq!(reference.revision, dictionary.revision);
                assert_eq!(reference.canonical, term.canonical);
                assert_eq!(reference.aliases, term.aliases);
                assert!(term.enabled);
                assert!(reference.alias.is_none());
                assert!(prompt.text.contains(&reference.canonical));
            }
        }
    }

    #[test]
    fn starter_has_four_natural_scenes_for_every_actual_bundled_dictionary() {
        let (dictionaries, ids) = fixtures();
        let prompts = generate_training_prompts(&dictionaries, &ids).unwrap();
        assert_eq!(dictionaries.len(), 25);
        assert_eq!(prompts.len(), 100);
        assert_eq!(
            prompts
                .iter()
                .map(|prompt| &prompt.id)
                .collect::<BTreeSet<_>>()
                .len(),
            100
        );
        assert_eq!(
            prompts
                .iter()
                .map(|prompt| &prompt.text)
                .collect::<BTreeSet<_>>()
                .len(),
            100
        );
        check_refs(&prompts, &dictionaries);
        for dictionary in &dictionaries {
            let related: Vec<_> = prompts
                .iter()
                .filter(|prompt| {
                    prompt
                        .dictionary_refs
                        .iter()
                        .any(|reference| reference.dictionary_id == dictionary.id)
                })
                .collect();
            assert_eq!(related.len(), 4, "{}", dictionary.id);
            assert_eq!(
                related
                    .iter()
                    .filter(|prompt| prompt.kind == TrainingItemKind::Short)
                    .count(),
                2
            );
            assert_eq!(
                related
                    .iter()
                    .filter(|prompt| prompt.kind == TrainingItemKind::Long)
                    .count(),
                2
            );
            assert!(related
                .iter()
                .all(|prompt| prompt.source == TrainingItemSource::DictionaryCurated));
        }
        let covered: BTreeSet<_> = prompts
            .iter()
            .flat_map(|prompt| &prompt.dictionary_refs)
            .map(|reference| reference.term_id.as_str())
            .collect();
        let total: BTreeSet<_> = dictionaries
            .iter()
            .flat_map(|dictionary| &dictionary.terms)
            .filter(|term| term.enabled)
            .map(|term| term.id.as_str())
            .collect();
        assert!(covered.len() >= 200 && covered.len() < total.len());
        println!(
            "curated scripts={}, unique enabled term IDs covered={}/{}, dictionaries={}",
            prompts.len(),
            covered.len(),
            total.len(),
            dictionaries.len()
        );
    }

    #[test]
    fn scripts_and_ids_are_idempotent_and_independent_of_catalog_selection_order() {
        let (mut dictionaries, mut ids) = fixtures();
        let before = dictionaries.clone();
        let expected = generate_training_prompts(&dictionaries, &ids).unwrap();
        assert_eq!(
            dictionaries, before,
            "generation does not mutate aliases or source dictionaries"
        );
        assert_eq!(
            generate_training_prompts(&dictionaries, &ids).unwrap(),
            expected
        );
        dictionaries.reverse();
        ids.reverse();
        ids.push(ids[0].clone());
        assert_eq!(
            generate_training_prompts(&dictionaries, &ids).unwrap(),
            expected
        );
    }

    #[test]
    fn frozen_revision_or_additional_origin_changes_identity_without_losing_dedup() {
        let (mut dictionaries, _) = fixtures();
        let selected = vec!["common.programming-languages".into()];
        let initial = generate_training_term_prompts(&dictionaries, &selected).unwrap();
        dictionaries
            .iter_mut()
            .find(|dictionary| dictionary.id == selected[0])
            .unwrap()
            .revision += 1;
        let changed = generate_training_term_prompts(&dictionaries, &selected).unwrap();
        assert_eq!(initial.len(), changed.len());
        for (before, after) in initial.iter().zip(&changed) {
            assert_eq!(before.text, after.text);
            assert_ne!(before.id, after.id);
        }
        let added = generate_training_term_prompts(
            &dictionaries,
            &[selected[0].clone(), "common.lang-rust".into()],
        )
        .unwrap();
        let single = changed
            .iter()
            .find(|prompt| {
                prompt
                    .dictionary_refs
                    .iter()
                    .any(|reference| reference.canonical == "Rust")
            })
            .unwrap();
        let merged = added
            .iter()
            .find(|prompt| {
                prompt
                    .dictionary_refs
                    .iter()
                    .any(|reference| reference.canonical == "Rust")
            })
            .unwrap();
        assert_eq!(single.text, merged.text);
        assert_ne!(single.id, merged.id);
        assert_eq!(merged.dictionary_refs.len(), 2);
    }

    #[test]
    fn disabled_or_edited_canonical_terms_are_not_invented_and_aliases_do_not_substitute() {
        let (mut dictionaries, _) = fixtures();
        let dictionary = dictionaries
            .iter_mut()
            .find(|dictionary| dictionary.id == "common.lang-rust")
            .unwrap();
        let rust = dictionary
            .terms
            .iter_mut()
            .find(|term| term.canonical == "Rust")
            .unwrap();
        rust.enabled = false;
        let option = dictionary
            .terms
            .iter_mut()
            .find(|term| term.canonical == "Option")
            .unwrap();
        option.canonical = "Custom option".into();
        option.aliases.push("Option".into());
        let prompts =
            generate_training_prompts(&dictionaries, &["common.lang-rust".into()]).unwrap();
        assert_eq!(prompts.len(), 4);
        assert_eq!(
            prompts
                .iter()
                .filter(|prompt| prompt.source == TrainingItemSource::DictionaryCurated)
                .count(),
            2
        );
        assert_eq!(
            prompts
                .iter()
                .filter(|prompt| prompt.source == TrainingItemSource::DictionaryTermTemplate)
                .count(),
            2
        );
        check_refs(&prompts, &dictionaries);
        assert!(!prompts.iter().any(|prompt| prompt
            .dictionary_refs
            .iter()
            .any(|reference| reference.canonical == "Rust" || reference.canonical == "Option")));
    }

    #[test]
    fn selected_subset_expansion_deduplicates_text_and_preserves_every_origin() {
        let (dictionaries, _) = fixtures();
        let ids = vec![
            "common.programming-languages".into(),
            "common.lang-rust".into(),
        ];
        let prompts = generate_training_term_prompts(&dictionaries, &ids).unwrap();
        check_refs(&prompts, &dictionaries);
        assert!(prompts
            .iter()
            .all(|prompt| prompt.source == TrainingItemSource::DictionaryTermTemplate));
        let rust = prompts
            .iter()
            .find(|prompt| {
                prompt
                    .dictionary_refs
                    .iter()
                    .any(|reference| reference.canonical == "Rust")
            })
            .unwrap();
        assert_eq!(rust.dictionary_refs.len(), 2);
        let represented: BTreeSet<_> = prompts
            .iter()
            .flat_map(|prompt| &prompt.dictionary_refs)
            .map(|reference| (reference.dictionary_id.as_str(), reference.term_id.as_str()))
            .collect();
        let selected: BTreeSet<_> = dictionaries
            .iter()
            .filter(|dictionary| ids.contains(&dictionary.id))
            .flat_map(|dictionary| {
                dictionary
                    .terms
                    .iter()
                    .filter(|term| term.enabled)
                    .map(move |term| (dictionary.id.as_str(), term.id.as_str()))
            })
            .collect();
        assert_eq!(represented, selected);
        assert_eq!(
            generate_training_term_prompts(&dictionaries, &ids).unwrap(),
            prompts
        );
    }

    #[test]
    fn large_expansion_unknown_selection_and_conflicting_ids_fail_without_partial_output() {
        let (mut dictionaries, ids) = fixtures();
        assert!(generate_training_term_prompts(&dictionaries, &ids).is_err());
        assert!(generate_training_prompts(&dictionaries, &[]).is_err());
        assert!(generate_training_prompts(&dictionaries, &["missing-pack".into()]).is_err());
        let mut conflict = dictionaries[0].clone();
        conflict.revision += 1;
        dictionaries.push(conflict);
        assert!(generate_training_prompts(&dictionaries, &[ids[0].clone()]).is_err());
    }

    #[test]
    fn custom_pack_gets_only_honestly_labeled_patterns_and_empty_packs_get_no_scripts() {
        let (mut dictionaries, _) = fixtures();
        let dictionary = &mut dictionaries[0];
        dictionary.id = "common.user-pack".into();
        dictionary.terms.truncate(1);
        let selected = vec![dictionary.id.clone()];
        let prompts = generate_training_prompts(&dictionaries, &selected).unwrap();
        assert_eq!(prompts.len(), 4);
        check_refs(&prompts, &dictionaries);
        assert!(prompts
            .iter()
            .all(|prompt| prompt.source == TrainingItemSource::DictionaryTermTemplate));
        dictionaries[0].terms[0].enabled = false;
        assert!(generate_training_prompts(&dictionaries, &selected)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn alias_practice_retains_canonical_target_and_freezes_each_distinct_pronunciation() {
        let (dictionaries, _) = fixtures();
        let mut pack = dictionaries
            .iter()
            .find(|dictionary| dictionary.id == "common.lang-rust")
            .unwrap()
            .clone();
        pack.id = "common.alias-practice".into();
        pack.terms.retain(|term| term.canonical == "Rust");
        pack.terms[0].aliases = vec!["раст".into(), "расст".into(), "рас  т".into()];
        let before = pack.clone();
        let selection = vec![pack.id.clone()];
        let prompts =
            generate_training_alias_prompts(std::slice::from_ref(&pack), &selection).unwrap();
        assert_eq!(prompts.len(), 3);
        assert_eq!(
            prompts
                .iter()
                .map(|prompt| &prompt.id)
                .collect::<BTreeSet<_>>()
                .len(),
            3
        );
        let aliases: BTreeSet<_> = prompts
            .iter()
            .map(|prompt| {
                assert!(prompt.text.contains("Rust"));
                assert!(!prompt.text.contains("раст"));
                assert!(!prompt.text.contains("расст"));
                assert!(!prompt.text.contains("рас  т"));
                assert_eq!(prompt.source, TrainingItemSource::DictionaryTermTemplate);
                let reference = &prompt.dictionary_refs[0];
                assert_eq!(reference.canonical, "Rust");
                assert_eq!(reference.aliases, pack.terms[0].aliases);
                assert_eq!(reference.dictionary_id, pack.id);
                assert_eq!(reference.revision, pack.revision);
                reference.alias.clone().unwrap()
            })
            .collect();
        assert_eq!(aliases, pack.terms[0].aliases.iter().cloned().collect());
        assert_eq!(
            generate_training_alias_prompts(std::slice::from_ref(&pack), &selection).unwrap(),
            prompts
        );
        assert_eq!(pack, before);
    }

    #[test]
    fn identical_alias_pairs_merge_all_origins_without_mixing_other_pronunciations() {
        let (dictionaries, _) = fixtures();
        let mut first = dictionaries[0].clone();
        first.id = "common.alias-a".into();
        first.terms.truncate(1);
        first.terms[0].canonical = "REST API".into();
        first.terms[0].aliases = vec!["рэст  эй пи ай".into(), "рест апи".into()];
        let mut second = first.clone();
        second.id = "common.alias-b".into();
        second.revision += 1;
        let ids = vec![first.id.clone(), second.id.clone()];
        let catalog = vec![first, second];
        let prompts = generate_training_alias_prompts(&catalog, &ids).unwrap();
        assert_eq!(prompts.len(), 2);
        for prompt in &prompts {
            assert!(prompt.text.contains("REST API"));
            assert_eq!(prompt.dictionary_refs.len(), 2);
            let alias = &prompt.dictionary_refs[0].alias;
            assert!(prompt
                .dictionary_refs
                .iter()
                .all(|reference| &reference.alias == alias));
            assert_ne!(
                prompt.dictionary_refs[0].dictionary_id,
                prompt.dictionary_refs[1].dictionary_id
            );
            assert_ne!(
                prompt.dictionary_refs[0].revision,
                prompt.dictionary_refs[1].revision
            );
        }
        let mut reversed = catalog.clone();
        reversed.reverse();
        assert_eq!(
            generate_training_alias_prompts(
                &reversed,
                &[ids[1].clone(), ids[0].clone(), ids[0].clone()]
            )
            .unwrap(),
            prompts
        );
    }

    #[test]
    fn alias_batch_rejects_over_limit_and_never_uses_disabled_or_missing_aliases() {
        let (dictionaries, _) = fixtures();
        let mut pack = dictionaries[0].clone();
        pack.id = "common.alias-bound".into();
        pack.terms.truncate(1);
        pack.terms[0].aliases.clear();
        let ids = vec![pack.id.clone()];
        assert!(
            generate_training_alias_prompts(std::slice::from_ref(&pack), &ids)
                .unwrap()
                .is_empty()
        );
        pack.terms[0].aliases.push("учебное произношение".into());
        pack.terms[0].enabled = false;
        assert!(
            generate_training_alias_prompts(std::slice::from_ref(&pack), &ids)
                .unwrap()
                .is_empty()
        );
        let seed = pack.terms[0].clone();
        pack.terms = (0..501)
            .map(|index| {
                let mut term = seed.clone();
                term.enabled = true;
                term.id = format!("alias-term-{index}");
                term.canonical = format!("AliasTerm{index}");
                term
            })
            .collect();
        let before = pack.clone();
        assert!(generate_training_alias_prompts(std::slice::from_ref(&pack), &ids).is_err());
        assert_eq!(pack, before);
        pack.terms.pop();
        assert_eq!(
            generate_training_alias_prompts(std::slice::from_ref(&pack), &ids)
                .unwrap()
                .len(),
            500
        );
    }
}
