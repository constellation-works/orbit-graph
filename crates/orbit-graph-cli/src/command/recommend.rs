#![expect(
    clippy::disallowed_methods,
    reason = "this unit owns the filesystem or process boundary it uses"
)]
use std::fs;
use std::path::PathBuf;

use clap::{Args, ValueEnum};

use orbit_graph::{
    GraphError, HybridTaskHit, RecommendationEngine, RecommendationInput, RecommendationLevel,
    RecommendationRequest, RecommendationVariant, TaskAssociation, WordIndexOptions,
    WordIndexPostingWeight, WordIndexSmoothingUnit, WordIndexTextFields,
};

use serde_json::{Value, json};

use super::{CliError, CommandContext, display_value, json_value, truncation_notice};
use crate::output::{Column, CommandOutput, TableView, View, ViewBlock};

#[derive(Debug, Args)]
#[command(group(
    clap::ArgGroup::new("intent")
        .required(true)
        .multiple(false)
        .args(["query", "task_id"])
))]
pub struct RecommendCommand {
    /// Free-text task/change query (mutually exclusive with --task-id).
    #[arg(long)]
    query: Option<String>,
    /// Target task ID (mutually exclusive with --query); its own delivery is excluded.
    #[arg(long)]
    task_id: Option<String>,
    /// Destination granularity.
    #[arg(long, value_enum, default_value_t = LevelArg::File)]
    level: LevelArg,
    /// Ranking strategy (primarily useful for evaluation and diagnosis).
    #[arg(long, value_enum, default_value_t = VariantArg::Combined)]
    variant: VariantArg,
    /// Maximum recommendations (1..=100).
    #[arg(long)]
    limit: Option<usize>,
    /// Landing branch whose history index should be used.
    #[arg(long, default_value = "main")]
    branch: String,
    /// Git revision expression; defaults to the current checkout commit.
    #[arg(long)]
    revision: Option<String>,
    /// Chronological evidence cutoff (RFC 3339 or unix:seconds).
    #[arg(long)]
    cutoff: Option<String>,
    /// JSON file containing the target task's authoritative pre-execution snapshot.
    #[arg(long, requires = "task_id")]
    task_snapshot: Option<PathBuf>,
    /// JSON file containing an array of externally ranked hybrid task hits.
    #[arg(long)]
    hybrid_hits: Option<PathBuf>,
    /// word_index: task text indexed and queried (default: title).
    #[arg(long, value_enum)]
    text_fields: Option<TextFieldsArg>,
    /// word_index: newest eligible deliveries in the window (default: 4000).
    #[arg(long)]
    window_size: Option<usize>,
    /// word_index: symbol boost b, at least 1 (default: 1.5).
    #[arg(long)]
    symbol_boost: Option<f64>,
    /// word_index: smallest posting that scores, at least 1 (default: 2).
    #[arg(long)]
    min_support: Option<usize>,
    /// word_index: smoothing constant, greater than 0 (default: 1).
    #[arg(long)]
    smoothing: Option<f64>,
    /// word_index: window-stopword share, in (0, 1] (default: 0.3).
    #[arg(long)]
    max_term_share: Option<f64>,
    /// word_index: symbol-first labels with line counts and status.
    #[arg(long)]
    symbol_first: bool,
    /// word_index: posting weight; non-presence needs --symbol-first (default: presence).
    #[arg(long, value_enum)]
    posting_weight: Option<PostingWeightArg>,
    /// word_index: smoothing unit for a weighted posting weight (default: tasks).
    #[arg(long, value_enum)]
    smoothing_unit: Option<SmoothingUnitArg>,
    /// word_index: weight of added contexts, 0 to 1; not 1 needs --symbol-first (default: 1).
    #[arg(long)]
    added_weight: Option<f64>,
}

impl RecommendCommand {
    /// Options when any word-index flag is set; the library rejects them
    /// for any other variant.
    fn word_index_options(&self) -> Option<WordIndexOptions> {
        let any = self.text_fields.is_some()
            || self.window_size.is_some()
            || self.symbol_boost.is_some()
            || self.min_support.is_some()
            || self.smoothing.is_some()
            || self.max_term_share.is_some()
            || self.symbol_first
            || self.posting_weight.is_some()
            || self.smoothing_unit.is_some()
            || self.added_weight.is_some();
        if !any {
            return None;
        }
        let defaults = WordIndexOptions::default();
        Some(WordIndexOptions {
            text_fields: self
                .text_fields
                .map_or(defaults.text_fields, TextFieldsArg::into_graph),
            window_size: self.window_size.unwrap_or(defaults.window_size),
            symbol_boost: self.symbol_boost.unwrap_or(defaults.symbol_boost),
            min_support: self.min_support.unwrap_or(defaults.min_support),
            smoothing: self.smoothing.unwrap_or(defaults.smoothing),
            max_term_share: self.max_term_share.unwrap_or(defaults.max_term_share),
            symbol_first: self.symbol_first,
            posting_weight: self
                .posting_weight
                .map_or(defaults.posting_weight, PostingWeightArg::into_graph),
            smoothing_unit: self
                .smoothing_unit
                .map_or(defaults.smoothing_unit, SmoothingUnitArg::into_graph),
            added_weight: self.added_weight.unwrap_or(defaults.added_weight),
        })
    }

    pub(crate) fn run(&self, context: &CommandContext) -> Result<serde_json::Value, CliError> {
        let input = match (&self.query, &self.task_id) {
            (Some(query), None) => RecommendationInput::Query(query.clone()),
            (None, Some(task_id)) => RecommendationInput::TaskId(task_id.clone()),
            _ => {
                return Err(CliError::Usage(
                    "exactly one of --query or --task-id is required".to_string(),
                ));
            }
        };
        let hybrid_hits = match &self.hybrid_hits {
            Some(path) => {
                let bytes = fs::read(path).map_err(|source| {
                    CliError::Graph(GraphError::io(
                        "read recommendation hybrid hits",
                        path,
                        source,
                    ))
                })?;
                serde_json::from_slice::<Vec<HybridTaskHit>>(bytes.as_slice()).map_err(|error| {
                    CliError::Input {
                        operation: "decode recommendation hybrid hits JSON",
                        reason: error.to_string(),
                    }
                })?
            }
            None => Vec::new(),
        };
        let request = RecommendationRequest {
            input,
            level: self.level.into_graph(),
            variant: self.variant.into_graph(),
            limit: self.limit,
            target_revision: self.revision.clone(),
            cutoff: self.cutoff.clone(),
            task_snapshot: self
                .task_snapshot
                .as_ref()
                .map(|path| read_json::<TaskAssociation>(path, "task snapshot"))
                .transpose()?,
            hybrid_hits,
            commit_text_weight: None,
            commit_text_exponent: None,
            word_index: self.word_index_options(),
        };
        let engine = RecommendationEngine::open(context.worktree_root(), self.branch.as_str())?;
        json_value(engine.recommend(&request)?)
    }
}

pub(crate) fn output(document: Value) -> CommandOutput {
    let freshness = format!(
        "{}: {}",
        display_value(&document["source_freshness"]["status"]),
        display_value(&document["source_freshness"]["reason"])
    );
    let fallbacks = document["fallbacks"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|fallback| display_value(&fallback["kind"]))
        .collect::<Vec<_>>()
        .join(", ");
    let mut table = TableView::new(vec![
        Column::number("rank"),
        Column::text("selector"),
        Column::number("score"),
        Column::text("evidence"),
        Column::text("freshness"),
    ]);
    if let Some(recommendations) = document["recommendations"].as_array() {
        for recommendation in recommendations {
            let mut evidence = recommendation["reasons"]
                .as_array()
                .into_iter()
                .flatten()
                .take(2)
                .map(|reason| {
                    format!(
                        "{} ({:+.3})",
                        display_value(&reason["explanation"]),
                        reason["contribution"].as_f64().unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>();
            if recommendation["file_fallback"].as_bool() == Some(true) {
                evidence.push(format!(
                    "fallback: {}",
                    display_value(&recommendation["fallback_reason"])
                ));
            }
            if !fallbacks.is_empty() {
                evidence.push(format!("limits: {fallbacks}"));
            }
            table.push_row([
                display_value(&recommendation["rank"]),
                display_value(&recommendation["selector"]),
                recommendation["score"]
                    .as_f64()
                    .map_or_else(|| "-".to_owned(), |score| format!("{score:.4}")),
                if evidence.is_empty() {
                    "no scored evidence".to_owned()
                } else {
                    evidence.join("; ")
                },
                freshness.clone(),
            ]);
        }
    }
    let empty = if fallbacks.is_empty() {
        format!("no recommendations; source freshness is {freshness}")
    } else {
        format!("no recommendations; {freshness}; fallbacks: {fallbacks}")
    };
    let view = View::Blocks(vec![ViewBlock::table(table.with_empty_message(empty))]);

    let notice = truncation_notice(
        &document,
        document["recommendations"].as_array().map_or(0, Vec::len),
        "recommendations",
        "raise --limit (at most 100) to see more",
    );
    let mut context = document.clone();
    let recommendations = context
        .as_object_mut()
        .and_then(|object| object.remove("recommendations"))
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default();
    let mut records = vec![json!({"record_type": "recommendation_context", "context": context})];
    records.extend(recommendations.into_iter().map(
        |recommendation| json!({"record_type": "recommendation", "recommendation": recommendation}),
    ));
    let mut output = CommandOutput::with_view(document, view).with_ndjson_records(records);
    if let Some(notice) = notice {
        output = output.with_notice(notice);
    }
    output
}

/// Ranking strategies, spelled as the `variant` field prints them so a
/// printed token is accepted back (STD-01 §R32). The earlier kebab-case
/// spellings stay accepted as hidden aliases (STD-01 §R35).
#[derive(Debug, Clone, Copy, ValueEnum)]
#[clap(rename_all = "snake_case")]
enum VariantArg {
    Combined,
    #[value(alias = "task-search-only")]
    TaskSearchOnly,
    #[value(alias = "graph-only")]
    GraphOnly,
    Frequency,
    WordIndex,
}

impl VariantArg {
    fn into_graph(self) -> RecommendationVariant {
        match self {
            Self::Combined => RecommendationVariant::Combined,
            Self::TaskSearchOnly => RecommendationVariant::TaskSearchOnly,
            Self::GraphOnly => RecommendationVariant::GraphOnly,
            Self::Frequency => RecommendationVariant::Frequency,
            Self::WordIndex => RecommendationVariant::WordIndex,
        }
    }
}

/// Word-index text sources, spelled as the `text_fields` option prints them.
#[derive(Debug, Clone, Copy, ValueEnum)]
#[clap(rename_all = "snake_case")]
enum TextFieldsArg {
    Title,
    TitleDescriptionCriteria,
}

impl TextFieldsArg {
    fn into_graph(self) -> WordIndexTextFields {
        match self {
            Self::Title => WordIndexTextFields::Title,
            Self::TitleDescriptionCriteria => WordIndexTextFields::TitleDescriptionCriteria,
        }
    }
}

/// Word-index posting weights, spelled as the `posting_weight` option prints them.
#[derive(Debug, Clone, Copy, ValueEnum)]
#[clap(rename_all = "snake_case")]
enum PostingWeightArg {
    Presence,
    SymbolFraction,
    DiffShare,
}

impl PostingWeightArg {
    fn into_graph(self) -> WordIndexPostingWeight {
        match self {
            Self::Presence => WordIndexPostingWeight::Presence,
            Self::SymbolFraction => WordIndexPostingWeight::SymbolFraction,
            Self::DiffShare => WordIndexPostingWeight::DiffShare,
        }
    }
}

/// Word-index smoothing units, spelled as the `smoothing_unit` option prints them.
#[derive(Debug, Clone, Copy, ValueEnum)]
#[clap(rename_all = "snake_case")]
enum SmoothingUnitArg {
    Tasks,
    Relative,
}

impl SmoothingUnitArg {
    fn into_graph(self) -> WordIndexSmoothingUnit {
        match self {
            Self::Tasks => WordIndexSmoothingUnit::Tasks,
            Self::Relative => WordIndexSmoothingUnit::Relative,
        }
    }
}

fn read_json<T: serde::de::DeserializeOwned>(
    path: &std::path::Path,
    description: &str,
) -> Result<T, CliError> {
    let bytes = fs::read(path).map_err(|source| {
        CliError::Graph(GraphError::io(
            "read recommendation JSON input",
            path,
            source,
        ))
    })?;
    serde_json::from_slice(bytes.as_slice()).map_err(|error| CliError::Input {
        operation: "decode recommendation JSON input",
        reason: format!("invalid {description}: {error}"),
    })
}

/// Destination granularities, spelled as the `level` field prints them.
#[derive(Debug, Clone, Copy, ValueEnum)]
#[clap(rename_all = "snake_case")]
enum LevelArg {
    File,
    Symbol,
}

impl LevelArg {
    fn into_graph(self) -> RecommendationLevel {
        match self {
            Self::File => RecommendationLevel::File,
            Self::Symbol => RecommendationLevel::Symbol,
        }
    }
}
