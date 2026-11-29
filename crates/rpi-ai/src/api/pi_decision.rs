//! Port of `packages/ai/src/api/pi-decision.ts` @ pi v1.7.0 (`fb0fe823`).
//!
//! The `pi-decision` API: pi's own decision protocol sent directly to a
//! backend. The request is a single POST of `{ model, context, options }` to
//! `<baseUrl>/decision`, and a `200 OK` response is a completed
//! `{ answers, usage?, responseId? }` JSON object. Errors use non-2xx HTTP
//! statuses with the `{ error: { message, code?, details? } }` envelope,
//! matching `pi-messages` and `pi-image`. Used by the Radius gateway provider.
//!
//! Intentional differences: `pi-decision.lazy.ts` is a code-splitting shim;
//! Rust links statically, so [`PiDecision`] is always available.

use std::sync::Arc;

use serde_json::{Map, Value, json};
use url::Url;

use crate::api::classifier_shared::{is_record, post_classifier_request, required_number};
use crate::api::json_request::parse_pi_usage;
use crate::types::{
    ApiKind, ClassifierAnswer, ClassifierBoolAnswer, ClassifierChoiceAnswer, ClassifierContext,
    ClassifierModel, ClassifierOptions, ClassifierQuestion, ClassifierResult,
    ClassifierScoreAnswer, ClassifierStopReason, ProviderClassifier,
};

const LABEL: &str = "Pi Decision";

/// `PiDecisionOptions extends ClassifierOptions`: the optional session id is
/// carried on [`ClassifierOptions::session_id`].
pub type PiDecisionOptions = ClassifierOptions;

/// The pi-decision api implementation (unit struct; stateless).
#[derive(Debug, Clone, Copy, Default)]
pub struct PiDecision;

impl ProviderClassifier for PiDecision {
    fn classify(
        &self,
        model: &ClassifierModel,
        context: &ClassifierContext,
        options: Option<&ClassifierOptions>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ClassifierResult> + Send + 'static>>
    {
        let model = model.clone();
        let context = context.clone();
        let options = options.cloned();
        Box::pin(async move { classify(&model, &context, options.as_ref()).await })
    }
}

/// `piDecisionApi()` (`api/pi-decision.lazy.ts`): the `ProviderClassifier`
/// value handed to the provider.
pub fn pi_decision_api() -> Arc<dyn ProviderClassifier> {
    Arc::new(PiDecision)
}

fn required_unit_interval(label: &str, value: &Value, field: &str) -> Result<f64, String> {
    let number = required_number(label, value, field)?;
    if !(0.0..=1.0).contains(&number) {
        return Err(format!("{label} returned out-of-range {field}: {number}"));
    }
    Ok(number)
}

fn parse_probabilities(
    value: &Value,
    id: &str,
    criteria: &std::collections::BTreeMap<String, String>,
) -> Result<std::collections::BTreeMap<String, f64>, String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("{LABEL} returned invalid probabilities for {id}"))?;
    let mut probabilities = std::collections::BTreeMap::new();
    for (choice, probability) in object {
        if !criteria.contains_key(choice) {
            return Err(format!(
                "{LABEL} returned unknown choice \"{choice}\" in probabilities for {id}"
            ));
        }
        probabilities.insert(
            choice.clone(),
            required_unit_interval(
                LABEL,
                probability,
                &format!("probability for {id}.{choice}"),
            )?,
        );
    }
    Ok(probabilities)
}

fn parse_answer(
    id: &str,
    question: &ClassifierQuestion,
    answer: &Value,
) -> Result<ClassifierAnswer, String> {
    if !is_record(answer) {
        return Err(format!("{LABEL} returned an invalid answer for {id}"));
    }
    match question {
        ClassifierQuestion::Choice(question) => {
            if answer.get("type").and_then(Value::as_str) != Some("choice") {
                return Err(format!("{LABEL} did not return a choice answer for {id}"));
            }
            let choice = answer
                .get("choice")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{LABEL} did not return a choice answer for {id}"))?;
            if !question.criteria.contains_key(choice) {
                return Err(format!(
                    "{LABEL} returned unknown choice \"{choice}\" for {id}"
                ));
            }
            Ok(ClassifierAnswer::Choice(ClassifierChoiceAnswer {
                choice: choice.to_owned(),
                probabilities: parse_probabilities(
                    answer.get("probabilities").unwrap_or(&Value::Null),
                    id,
                    &question.criteria,
                )?,
                confidence: required_unit_interval(
                    LABEL,
                    answer.get("confidence").unwrap_or(&Value::Null),
                    &format!("confidence for {id}"),
                )?,
            }))
        }
        ClassifierQuestion::Score(question) => {
            if answer.get("type").and_then(Value::as_str) != Some("score") {
                return Err(format!("{LABEL} did not return a score answer for {id}"));
            }
            let score = required_number(
                LABEL,
                answer.get("score").unwrap_or(&Value::Null),
                &format!("score for {id}"),
            )?;
            let max_score = question.criteria.len().saturating_sub(1) as f64;
            if score < 0.0 || score > max_score {
                return Err(format!(
                    "{LABEL} returned out-of-range score for {id}: {score}"
                ));
            }
            Ok(ClassifierAnswer::Score(ClassifierScoreAnswer {
                score,
                confidence: required_unit_interval(
                    LABEL,
                    answer.get("confidence").unwrap_or(&Value::Null),
                    &format!("confidence for {id}"),
                )?,
            }))
        }
        ClassifierQuestion::Bool(_) => {
            if answer.get("type").and_then(Value::as_str) != Some("bool") {
                return Err(format!("{LABEL} did not return a bool answer for {id}"));
            }
            Ok(ClassifierAnswer::Bool(ClassifierBoolAnswer {
                probability: required_unit_interval(
                    LABEL,
                    answer.get("probability").unwrap_or(&Value::Null),
                    &format!("probability for {id}"),
                )?,
            }))
        }
    }
}

fn parse_answers(
    value: &Value,
    context: &ClassifierContext,
) -> Result<std::collections::BTreeMap<String, ClassifierAnswer>, String> {
    if !is_record(value) {
        return Err(format!("{LABEL} returned an unexpected response"));
    }
    let mut answers = std::collections::BTreeMap::new();
    for (id, question) in &context.questions {
        let Some(answer) = value.get(id) else {
            return Err(format!("{LABEL} did not return an answer for {id}"));
        };
        answers.insert(id.clone(), parse_answer(id, question, answer)?);
    }
    Ok(answers)
}

/// Classification through pi's canonical `POST <baseUrl>/decision` protocol.
pub async fn classify(
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: Option<&ClassifierOptions>,
) -> ClassifierResult {
    let mut output = ClassifierResult {
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        answers: std::collections::BTreeMap::new(),
        usage: None,
        response_id: None,
        stop_reason: ClassifierStopReason::Stop,
        error_message: None,
        timestamp: crate::images::images_models::now_ms(),
    };
    if let Err(message) = classify_inner(model, context, options, &mut output).await {
        output.answers.clear();
        output.stop_reason = if options
            .and_then(|options| options.signal.as_ref())
            .is_some_and(|signal| signal.is_cancelled())
        {
            ClassifierStopReason::Aborted
        } else {
            ClassifierStopReason::Error
        };
        output.error_message = Some(message);
    }
    output
}

async fn classify_inner(
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: Option<&ClassifierOptions>,
    output: &mut ClassifierResult,
) -> Result<(), String> {
    if model.api.as_str() != ApiKind::PI_DECISION {
        return Err(format!("Unsupported classifier API: {}", model.api));
    }
    let images = context.images.clone().unwrap_or_default();
    if !images.is_empty() && !model.input.contains(&crate::types::InputModality::Image) {
        return Err(format!(
            "{LABEL} model {} does not support image input",
            model.id
        ));
    }
    let url = Url::parse(&format!(
        "{}/decision",
        model.base_url.trim_end_matches('/')
    ))
    .map_err(|error| format!("{LABEL} returned an unexpected response: {error}"))?;

    let questions: Map<String, Value> = context
        .questions
        .iter()
        .map(|(id, question)| {
            (
                id.clone(),
                serde_json::to_value(question).unwrap_or(Value::Null),
            )
        })
        .collect();
    let mut wire_context = Map::new();
    wire_context.insert("state".to_owned(), Value::Object(context.state.clone()));
    if !images.is_empty() {
        wire_context.insert(
            "images".to_owned(),
            serde_json::to_value(&images).unwrap_or(Value::Null),
        );
    }
    wire_context.insert("questions".to_owned(), Value::Object(questions));
    let mut body = Map::new();
    body.insert("model".to_owned(), json!(model.id));
    body.insert("context".to_owned(), Value::Object(wire_context));
    if let Some(session_id) = options.and_then(|options| options.session_id.clone()) {
        body.insert("options".to_owned(), json!({"sessionId": session_id}));
    }

    let (body, _) = post_classifier_request(LABEL, url, model, Value::Object(body), options, &[])
        .await
        .map_err(|error| error.message)?;
    if !is_record(&body) {
        return Err(format!("{LABEL} returned an unexpected response"));
    }
    if let Some(response_id) = body
        .get("responseId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        output.response_id = Some(response_id.to_owned());
    }
    output.usage = parse_pi_usage(body.get("usage"), &model.cost);
    output.answers = parse_answers(body.get("answers").unwrap_or(&Value::Null), context)?;
    Ok(())
}
