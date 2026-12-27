//! Bridge dx interactive questions to ACP form elicitation.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use agent_client_protocol::v1::schema as v1;
use agent_client_protocol::v2::schema as v2;
use async_trait::async_trait;
use dx_core::question::{
    Question, QuestionAnswer, QuestionOutcome, QuestionRequest, QuestionRouter,
};

use crate::protocol::{ConnectionHandle, Version};

const FORM_MESSAGE: &str = "The assistant needs your answer.";

#[derive(Debug, Clone)]
pub(crate) struct AcpQuestionRouter {
    connection: ConnectionHandle,
    version: Version,
    elicitation_form: bool,
    session_id: Arc<OnceLock<String>>,
}

impl AcpQuestionRouter {
    pub(crate) fn new(
        connection: ConnectionHandle,
        version: Version,
        elicitation_form: bool,
        session_id: Arc<OnceLock<String>>,
    ) -> Self {
        Self {
            connection,
            version,
            elicitation_form,
            session_id,
        }
    }
}

#[async_trait]
impl QuestionRouter for AcpQuestionRouter {
    async fn ask(&self, request: QuestionRequest) -> QuestionOutcome {
        if !self.elicitation_form {
            return QuestionOutcome::Unavailable(
                "the ACP client does not support form elicitation".to_owned(),
            );
        }

        let Some(session_id) = self.session_id.get() else {
            return QuestionOutcome::Unavailable(
                "the session is not ready for questions".to_owned(),
            );
        };

        let form = build_form(&request);

        let response = match self.version {
            Version::V1 => match self
                .connection
                .send_v1_elicitation(v1_request(session_id, &form))
                .await
            {
                Ok(response) => ResponseAction::from_v1(&response.action),
                Err(_) => {
                    return QuestionOutcome::Unavailable(
                        "the ACP client did not answer the question".to_owned(),
                    );
                }
            },
            Version::V2 => match self
                .connection
                .send_v2_elicitation(v2_request(session_id, &form))
                .await
            {
                Ok(response) => ResponseAction::from_v2(&response.action),
                Err(_) => {
                    return QuestionOutcome::Unavailable(
                        "the ACP client did not answer the question".to_owned(),
                    );
                }
            },
        };

        match response {
            ResponseAction::Accept(content) => match parse_answers(&request.questions, &content) {
                Ok(answers) => QuestionOutcome::Answered(answers),
                Err(reason) => QuestionOutcome::Unavailable(reason),
            },
            ResponseAction::Decline => {
                QuestionOutcome::Unavailable("the user declined to answer the question".to_owned())
            }
            ResponseAction::Cancel => {
                QuestionOutcome::Unavailable("the question was cancelled".to_owned())
            }
            ResponseAction::Unsupported => QuestionOutcome::Unavailable(
                "the ACP client returned an unsupported elicitation response".to_owned(),
            ),
        }
    }
}

enum ResponseAction {
    Accept(BTreeMap<String, AnswerValue>),
    Decline,
    Cancel,
    Unsupported,
}

impl ResponseAction {
    fn from_v1(action: &v1::ElicitationAction) -> Self {
        match action {
            v1::ElicitationAction::Accept(accept) => {
                let mut content = BTreeMap::new();
                if let Some(values) = &accept.content {
                    for (key, value) in values {
                        content.insert(key.clone(), AnswerValue::from_v1(value));
                    }
                }
                Self::Accept(content)
            }
            v1::ElicitationAction::Decline => Self::Decline,
            v1::ElicitationAction::Cancel => Self::Cancel,
            _ => Self::Unsupported,
        }
    }

    fn from_v2(action: &v2::ElicitationAction) -> Self {
        match action {
            v2::ElicitationAction::Accept(accept) => {
                let mut content = BTreeMap::new();
                if let Some(values) = &accept.content {
                    for (key, value) in values {
                        content.insert(key.clone(), AnswerValue::from_v2(value));
                    }
                }
                Self::Accept(content)
            }
            v2::ElicitationAction::Decline => Self::Decline,
            v2::ElicitationAction::Cancel => Self::Cancel,
            _ => Self::Unsupported,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum AnswerValue {
    String(String),
    StringArray(Vec<String>),
    Boolean(bool),
    Other,
}

impl AnswerValue {
    fn from_v1(value: &v1::ElicitationContentValue) -> Self {
        match value {
            v1::ElicitationContentValue::String(value) => Self::String(value.clone()),
            v1::ElicitationContentValue::StringArray(values) => Self::StringArray(values.clone()),
            v1::ElicitationContentValue::Boolean(value) => Self::Boolean(*value),
            _ => Self::Other,
        }
    }

    fn from_v2(value: &v2::ElicitationContentValue) -> Self {
        match value {
            v2::ElicitationContentValue::String(value) => Self::String(value.clone()),
            v2::ElicitationContentValue::StringArray(values) => Self::StringArray(values.clone()),
            v2::ElicitationContentValue::Boolean(value) => Self::Boolean(*value),
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OptionChoice {
    index: usize,
    label: String,
    description: Option<String>,
}

impl OptionChoice {
    fn value(&self) -> String {
        self.index.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FieldKind {
    SingleSelect(Vec<OptionChoice>),
    MultiSelect(Vec<OptionChoice>),
    FreeText,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FormField {
    name: String,
    title: String,
    description: String,
    kind: FieldKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FormSpec {
    message: String,
    fields: Vec<FormField>,
}

fn describe_question(question: &Question) -> String {
    let mut description = question.question.clone();
    if !question.options.is_empty() {
        description.push_str("\nOptions:");
        for (index, option) in question.options.iter().enumerate() {
            description.push_str(&format!("\n{index}: {}", option.label));
            if !option.description.trim().is_empty() {
                description.push_str(&format!(" — {}", option.description.trim()));
            }
            if let Some(preview) = option
                .preview
                .as_deref()
                .filter(|preview| !preview.trim().is_empty())
            {
                description.push_str(&format!("\nPreview:\n{preview}"));
            }
        }
    }
    description
}

fn build_form(request: &QuestionRequest) -> FormSpec {
    let mut fields = Vec::new();

    for (index, question) in request.questions.iter().enumerate() {
        let number = index + 1;
        let description = describe_question(question);
        let choices = question
            .options
            .iter()
            .enumerate()
            .map(|(index, option)| OptionChoice {
                index,
                label: option.label.clone(),
                description: Some(option.description.clone())
                    .filter(|description| !description.trim().is_empty()),
            })
            .collect::<Vec<_>>();

        let kind = if question.multi_select {
            FieldKind::MultiSelect(choices)
        } else {
            FieldKind::SingleSelect(choices)
        };

        fields.push(FormField {
            name: format!("q{number}"),
            title: question.header.clone(),
            description: description.clone(),
            kind,
        });

        fields.push(FormField {
            name: format!("q{number}_custom"),
            title: format!("Other answer for {}", question.header),
            description: "Optional free-form answer.".to_owned(),
            kind: FieldKind::FreeText,
        });
    }

    FormSpec {
        message: FORM_MESSAGE.to_owned(),
        fields,
    }
}

fn v1_enum_options(choices: &[OptionChoice]) -> Vec<v1::EnumOption> {
    choices
        .iter()
        .map(|choice| {
            let mut option = v1::EnumOption::new(choice.value(), choice.label.clone());
            if let Some(description) = &choice.description {
                option = option.description(description.clone());
            }
            option
        })
        .collect()
}

fn v2_enum_options(choices: &[OptionChoice]) -> Vec<v2::EnumOption> {
    choices
        .iter()
        .map(|choice| {
            let mut option = v2::EnumOption::new(choice.value(), choice.label.clone());
            if let Some(description) = &choice.description {
                option = option.description(description.clone());
            }
            option
        })
        .collect()
}

fn v1_schema(form: &FormSpec) -> v1::ElicitationSchema {
    let mut schema = v1::ElicitationSchema::new();

    for field in &form.fields {
        match &field.kind {
            FieldKind::SingleSelect(choices) => {
                let property = v1::StringPropertySchema::new()
                    .title(field.title.clone())
                    .description(field.description.clone())
                    .one_of(Some(v1_enum_options(choices)));
                schema = schema.property(field.name.clone(), property, false);
            }
            FieldKind::MultiSelect(choices) => {
                let property = v1::MultiSelectPropertySchema::titled(v1_enum_options(choices))
                    .title(field.title.clone())
                    .description(field.description.clone());
                schema = schema.property(field.name.clone(), property, false);
            }
            FieldKind::FreeText => {
                let property = v1::StringPropertySchema::new()
                    .title(field.title.clone())
                    .description(field.description.clone());
                schema = schema.property(field.name.clone(), property, false);
            }
        }
    }

    schema
}

fn v2_schema(form: &FormSpec) -> v2::ElicitationSchema {
    let mut schema = v2::ElicitationSchema::new();

    for field in &form.fields {
        match &field.kind {
            FieldKind::SingleSelect(choices) => {
                let property = v2::StringPropertySchema::new()
                    .title(field.title.clone())
                    .description(field.description.clone())
                    .one_of(Some(v2_enum_options(choices)));
                schema = schema.property(field.name.clone(), property, false);
            }
            FieldKind::MultiSelect(choices) => {
                let property = v2::MultiSelectPropertySchema::titled(v2_enum_options(choices))
                    .title(field.title.clone())
                    .description(field.description.clone());
                schema = schema.property(field.name.clone(), property, false);
            }
            FieldKind::FreeText => {
                let property = v2::StringPropertySchema::new()
                    .title(field.title.clone())
                    .description(field.description.clone());
                schema = schema.property(field.name.clone(), property, false);
            }
        }
    }

    schema
}

fn v1_request(session_id: &str, form: &FormSpec) -> v1::CreateElicitationRequest {
    let mode = v1::ElicitationMode::Form(v1::ElicitationFormMode::new(
        v1::ElicitationSessionScope::new(session_id.to_owned()),
        v1_schema(form),
    ));
    v1::CreateElicitationRequest::new(mode, form.message.clone())
}

fn v2_request(session_id: &str, form: &FormSpec) -> v2::CreateElicitationRequest {
    let mode = v2::ElicitationMode::Form(v2::ElicitationFormMode::new(
        v2::ElicitationSessionScope::new(session_id.to_owned()),
        v2_schema(form),
    ));
    v2::CreateElicitationRequest::new(mode, form.message.clone())
}

pub(crate) fn parse_answers(
    questions: &[Question],
    content: &BTreeMap<String, AnswerValue>,
) -> Result<Vec<QuestionAnswer>, String> {
    if content.is_empty() {
        return Err("the client returned an empty answer".to_owned());
    }

    let mut answers = Vec::with_capacity(questions.len());

    for (index, question) in questions.iter().enumerate() {
        let number = index + 1;
        let select_key = format!("q{number}");
        let custom_key = format!("q{number}_custom");

        let selected = match content.get(&select_key) {
            None => Vec::new(),
            Some(AnswerValue::String(value)) if question.multi_select => {
                return Err(format!(
                    "the client returned an invalid selection for question {number}"
                ));
            }
            Some(AnswerValue::StringArray(_)) if !question.multi_select => {
                return Err(format!(
                    "the client returned an invalid selection for question {number}"
                ));
            }
            Some(AnswerValue::String(value)) => {
                let value = value.trim();
                if value.is_empty() {
                    Vec::new()
                } else {
                    vec![parse_index(question, value)?]
                }
            }
            Some(AnswerValue::StringArray(values)) => {
                let mut indexes = Vec::new();
                for value in values {
                    let index = parse_index(question, value.trim())?;
                    if !indexes.contains(&index) {
                        indexes.push(index);
                    }
                }
                indexes.sort_unstable();
                indexes
            }
            Some(_) => {
                return Err(format!(
                    "the client returned an invalid selection for question {number}"
                ));
            }
        };

        let custom = match content.get(&custom_key) {
            None => None,
            Some(AnswerValue::String(value)) => {
                if value.trim().is_empty() {
                    None
                } else {
                    Some(value.clone())
                }
            }
            Some(_) => {
                return Err(format!(
                    "the client returned an invalid custom answer for question {number}"
                ));
            }
        };

        if selected.is_empty() && custom.is_none() {
            return Err(format!(
                "the client returned an incomplete answer for question {number}"
            ));
        }

        answers.push(QuestionAnswer {
            header: question.header.clone(),
            question: question.question.clone(),
            selected,
            custom,
        });
    }

    Ok(answers)
}

fn parse_index(question: &Question, value: &str) -> Result<usize, String> {
    let index = value
        .parse::<usize>()
        .map_err(|_| "the client returned an invalid option selection".to_owned())?;

    if index >= question.options.len() {
        return Err("the client returned an invalid option selection".to_owned());
    }

    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dx_core::question::QuestionOption;

    fn sample_request() -> QuestionRequest {
        QuestionRequest {
            questions: vec![
                Question {
                    header: "Scope".to_owned(),
                    question: "Which files?".to_owned(),
                    options: vec![
                        QuestionOption {
                            label: "src".to_owned(),
                            description: "source files".to_owned(),
                            preview: Some("preview-src".to_owned()),
                        },
                        QuestionOption {
                            label: "tests".to_owned(),
                            description: String::new(),
                            preview: None,
                        },
                    ],
                    multi_select: false,
                },
                Question {
                    header: "Extras".to_owned(),
                    question: "Which extras?".to_owned(),
                    options: vec![
                        QuestionOption {
                            label: "docs".to_owned(),
                            description: "documentation".to_owned(),
                            preview: None,
                        },
                        QuestionOption {
                            label: "bench".to_owned(),
                            description: String::new(),
                            preview: None,
                        },
                    ],
                    multi_select: true,
                },
            ],
        }
    }

    #[test]
    fn form_schema_carries_question_details_and_custom_fields() {
        let form = build_form(&sample_request());
        assert_eq!(form.fields.len(), 4);

        let v1 = v1_request("session-1", &form);
        assert_eq!(v1.message, FORM_MESSAGE);
        let v1::ElicitationMode::Form(mode) = v1.mode else {
            panic!("expected form mode");
        };
        let v1::ElicitationScope::Session(scope) = &mode.scope else {
            panic!("expected session scope");
        };
        assert_eq!(scope.session_id.to_string(), "session-1");
        let schema = mode.requested_schema;
        assert_eq!(schema.properties.len(), 4);

        let single = match &schema.properties["q1"] {
            v1::ElicitationPropertySchema::String(property) => property,
            other => panic!("expected string property, got {other:?}"),
        };
        assert_eq!(single.title.as_deref(), Some("Scope"));
        let description = single.description.as_deref().expect("description");
        assert!(description.contains("Which files?"), "{description}");
        assert!(description.contains("source files"), "{description}");
        assert!(description.contains("preview-src"), "{description}");
        let one_of = single.one_of.as_ref().expect("one_of");
        assert_eq!(one_of.len(), 2);
        assert_eq!(one_of[0].value, "0");
        assert_eq!(one_of[0].title, "src");

        assert!(matches!(
            schema.properties["q2"],
            v1::ElicitationPropertySchema::Array(_)
        ));
        assert!(matches!(
            schema.properties["q1_custom"],
            v1::ElicitationPropertySchema::String(_)
        ));

        let v2 = v2_request("session-1", &form);
        let v2::ElicitationMode::Form(mode) = v2.mode else {
            panic!("expected form mode");
        };
        assert_eq!(mode.requested_schema.properties.len(), 4);
        assert!(matches!(
            mode.requested_schema.properties["q2"],
            v2::ElicitationPropertySchema::Array(_)
        ));
    }

    #[test]
    fn accepted_content_maps_to_sorted_answers_and_custom_text() {
        let request = sample_request();
        let mut content = BTreeMap::new();
        content.insert("q1".to_owned(), AnswerValue::String("1".to_owned()));
        content.insert(
            "q1_custom".to_owned(),
            AnswerValue::String("and benches".to_owned()),
        );
        content.insert(
            "q2".to_owned(),
            AnswerValue::StringArray(vec!["1".to_owned(), "0".to_owned()]),
        );

        let answers = parse_answers(&request.questions, &content).expect("answers");
        assert_eq!(answers.len(), 2);
        assert_eq!(answers[0].header, "Scope");
        assert_eq!(answers[0].selected, vec![1]);
        assert_eq!(answers[0].custom.as_deref(), Some("and benches"));
        assert_eq!(answers[1].selected, vec![0, 1]);
        assert_eq!(answers[1].custom, None);
    }

    #[test]
    fn custom_only_answers_are_preserved() {
        let request = sample_request();
        let mut content = BTreeMap::new();
        content.insert(
            "q1_custom".to_owned(),
            AnswerValue::String("everything".to_owned()),
        );
        content.insert(
            "q2".to_owned(),
            AnswerValue::StringArray(vec!["1".to_owned()]),
        );

        let answers = parse_answers(&request.questions, &content).expect("answers");
        assert_eq!(answers[0].selected, Vec::<usize>::new());
        assert_eq!(answers[0].custom.as_deref(), Some("everything"));
    }

    #[test]
    fn empty_malformed_and_incomplete_answers_are_rejected() {
        let request = sample_request();
        assert!(parse_answers(&request.questions, &BTreeMap::new()).is_err());

        let mut wrong_type = BTreeMap::new();
        wrong_type.insert(
            "q1".to_owned(),
            AnswerValue::StringArray(vec!["0".to_owned()]),
        );
        wrong_type.insert("q2".to_owned(), AnswerValue::String("0".to_owned()));
        assert!(parse_answers(&request.questions, &wrong_type).is_err());

        let mut out_of_range = BTreeMap::new();
        out_of_range.insert("q1".to_owned(), AnswerValue::String("7".to_owned()));
        out_of_range.insert(
            "q2".to_owned(),
            AnswerValue::StringArray(vec!["0".to_owned()]),
        );
        assert!(parse_answers(&request.questions, &out_of_range).is_err());

        let mut incomplete = BTreeMap::new();
        incomplete.insert("q1".to_owned(), AnswerValue::String("0".to_owned()));
        assert!(parse_answers(&request.questions, &incomplete).is_err());
    }
}
