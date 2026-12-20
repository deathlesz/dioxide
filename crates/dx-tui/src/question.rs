use async_trait::async_trait;
use dx_core::question::{
    Question, QuestionAnswer, QuestionOutcome, QuestionRequest, QuestionRouter,
};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio::sync::{mpsc, oneshot};

use crate::edit::Editor;
use crate::state::AppState;

/// A question waiting for the user's answer.
#[derive(Debug)]
pub struct PendingQuestion {
    pub request: QuestionRequest,
    pub respond: oneshot::Sender<Vec<QuestionAnswer>>,
}

impl PendingQuestion {
    pub fn is_closed(&self) -> bool {
        self.respond.is_closed()
    }

    pub fn answer(self, answers: Vec<QuestionAnswer>) -> bool {
        self.respond.send(answers).is_ok()
    }

    pub fn cancel(self) {
        drop(self.respond);
    }
}

/// Routes structured questions to the TUI.
#[derive(Debug, Clone)]
pub struct TuiQuestionRouter {
    sender: mpsc::Sender<PendingQuestion>,
}

impl TuiQuestionRouter {
    pub fn new(sender: mpsc::Sender<PendingQuestion>) -> Self {
        Self { sender }
    }
}

#[async_trait]
impl QuestionRouter for TuiQuestionRouter {
    async fn ask(&self, request: QuestionRequest) -> QuestionOutcome {
        let (respond, answer) = oneshot::channel();

        match self.sender.try_send(PendingQuestion { request, respond }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                return QuestionOutcome::Unavailable(
                    "the terminal interface is busy with another question".to_owned(),
                );
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return QuestionOutcome::Unavailable(
                    "the terminal interface is not running".to_owned(),
                );
            }
        }

        match answer.await {
            Ok(answers) => QuestionOutcome::Answered(answers),
            Err(_) => QuestionOutcome::Unavailable(
                "the question dialog was closed without an answer".to_owned(),
            ),
        }
    }
}

#[derive(Debug, Clone)]
pub struct QuestionProgress {
    pub request: QuestionRequest,
    /// Current question; `questions.len()` is the Review step of a multi-question
    /// request.
    pub index: usize,
    pub answers: Vec<QuestionAnswer>,
    pub custom_mode: bool,
    pub custom: Editor,
    /// Free-form answer saved in multi-select mode until `Done` stores it.
    pub custom_draft: Option<String>,
    /// Checked options of the current multi-select question, ascending.
    pub checked: Vec<usize>,
    /// Option row selected with the arrow keys. Rows are the options, then the
    /// `Type something.` row, then `Done` for a multi-select question.
    pub highlight: usize,
}

impl QuestionProgress {
    pub fn begin(request: QuestionRequest) -> Self {
        Self {
            request,
            index: 0,
            answers: Vec::new(),
            custom_mode: false,
            custom: Editor::new(),
            custom_draft: None,
            checked: Vec::new(),
            highlight: 0,
        }
    }

    /// Whether the request is showing its Review step.
    pub fn review(&self) -> bool {
        self.index >= self.request.questions.len()
    }

    pub fn current(&self) -> Option<&Question> {
        self.request.questions.get(self.index)
    }

    /// Whether the current question accepts several options.
    pub fn is_multi(&self) -> bool {
        self.current().is_some_and(|question| question.multi_select)
    }

    /// Number of selectable rows: every option, `Type something.`, and `Done`
    /// for a multi-select question.
    fn row_count(&self) -> usize {
        self.current()
            .map(|question| question.options.len() + 1 + usize::from(question.multi_select))
            .unwrap_or(0)
    }

    /// Move the highlighted row, clamped to the current question.
    pub fn move_highlight(&mut self, down: bool) {
        let last = self.row_count().saturating_sub(1);

        self.highlight = if down {
            (self.highlight + 1).min(last)
        } else {
            self.highlight.saturating_sub(1)
        };
    }

    /// Whether the highlight is on the `Type something.` row.
    pub fn on_custom_row(&self) -> bool {
        self.current()
            .is_some_and(|question| self.highlight == question.options.len())
    }

    /// Whether the highlight is on the `Done` row.
    pub fn on_done_row(&self) -> bool {
        self.is_multi()
            && self
                .current()
                .is_some_and(|question| self.highlight == question.options.len() + 1)
    }

    /// Check or uncheck one option of the current multi-select question.
    pub fn toggle_option(&mut self, option: usize) {
        let Some(question) = self.current() else {
            return;
        };

        if !question.multi_select || option >= question.options.len() {
            return;
        }

        match self.checked.binary_search(&option) {
            Ok(position) => {
                self.checked.remove(position);
            }
            Err(position) => self.checked.insert(position, option),
        }
    }

    pub fn choose(&mut self, option: usize) -> Option<Vec<QuestionAnswer>> {
        let question = self.current()?.clone();

        if question.multi_select || option >= question.options.len() {
            return None;
        }

        let answers = self.record(QuestionAnswer {
            header: question.header.clone(),
            question: question.question.clone(),
            selected: vec![option],
            custom: None,
        });

        self.custom.clear();
        self.custom_mode = false;
        answers
    }

    /// Submit the typed answer. A single-select question records it and moves
    /// on; a multi-select question keeps it as a draft beside the checked
    /// options until `Done`.
    pub fn submit_custom(&mut self) -> Option<Vec<QuestionAnswer>> {
        let text = self.custom.as_str().trim().to_owned();

        if self.is_multi() {
            self.custom_draft = (!text.is_empty()).then_some(text);
            self.custom.clear();
            self.custom_mode = false;

            return None;
        }

        if text.is_empty() {
            return None;
        }

        let question = self.current()?.clone();
        let answers = self.record(QuestionAnswer {
            header: question.header.clone(),
            question: question.question.clone(),
            selected: Vec::new(),
            custom: Some(text),
        });

        self.custom.clear();
        self.custom_mode = false;
        answers
    }

    /// Finish the current multi-select question. `None` while nothing is
    /// checked and no free-form answer was typed.
    pub fn done(&mut self) -> Option<Vec<QuestionAnswer>> {
        if !self.is_multi() || (self.checked.is_empty() && self.custom_draft.is_none()) {
            return None;
        }

        let question = self.current()?.clone();
        let answers = self.record(QuestionAnswer {
            header: question.header.clone(),
            question: question.question.clone(),
            selected: self.checked.clone(),
            custom: self.custom_draft.clone(),
        });

        self.custom.clear();
        self.custom_mode = false;
        answers
    }

    /// Store an answer for the current question, discarding any answers after
    /// it: changing an earlier choice invalidates the later ones.
    fn record(&mut self, answer: QuestionAnswer) -> Option<Vec<QuestionAnswer>> {
        self.answers.truncate(self.index);
        self.answers.push(answer);
        self.advance()
    }

    /// A single-question request submits as soon as it is answered; a longer
    /// one moves to the next question and finally to Review.
    fn advance(&mut self) -> Option<Vec<QuestionAnswer>> {
        if self.request.questions.len() == 1 {
            self.reset_question();

            return Some(self.answers.clone());
        }

        self.index += 1;
        self.reset_question();

        None
    }

    fn reset_question(&mut self) {
        self.highlight = 0;
        self.custom_mode = false;
        self.custom.clear();
        self.custom_draft = None;
        self.checked.clear();
    }

    /// Move back one question and restore the answer already given for it.
    /// Returns `false` on the first question.
    pub fn back(&mut self) -> bool {
        if self.index == 0 {
            return false;
        }

        self.index -= 1;
        self.restore_highlight();

        true
    }

    /// Move forward when the current question has an answer. Returns `false`
    /// at the end or while the current question is unanswered.
    pub fn forward(&mut self) -> bool {
        if self.review() || self.answers.len() <= self.index {
            return false;
        }

        if self.request.questions.len() == 1 {
            return false;
        }

        self.index += 1;

        if self.review() {
            self.reset_question();
        } else {
            self.restore_highlight();
        }

        true
    }

    /// Submit the reviewed answers. `None` unless every question is answered.
    pub fn submit_review(&mut self) -> Option<Vec<QuestionAnswer>> {
        if !self.review() || self.answers.len() < self.request.questions.len() {
            return None;
        }

        Some(self.answers.clone())
    }

    fn restore_highlight(&mut self) {
        self.reset_question();

        let Some(answer) = self.answers.get(self.index).cloned() else {
            return;
        };

        self.checked = answer.selected.clone();
        self.custom_draft = answer.custom.clone();

        if let Some(first) = answer.selected.first() {
            self.highlight = *first;
        } else if answer.custom.is_some() {
            self.highlight = self.current().map(|q| q.options.len()).unwrap_or(0);
        }

        if !self.is_multi() && answer.custom.is_some() {
            self.custom_mode = true;
            self.custom.set_text(answer.custom.unwrap_or_default());
        }
    }

    pub fn answers(&self) -> &[QuestionAnswer] {
        &self.answers
    }

    pub fn is_custom(&self) -> bool {
        self.custom_mode
    }

    pub fn toggle_custom(&mut self) {
        self.custom_mode = true;
        self.custom.clear();

        if let Some(draft) = &self.custom_draft {
            self.custom.set_text(draft.clone());
        }
    }
}

/// Route one key to the open question form.
///
/// The form owns its progress: it takes it out of the app state so the answer
/// path can borrow the rest of the state, and puts it back unless the key
/// closed the form.
pub(crate) fn handle_key(
    state: &mut AppState,
    key: KeyEvent,
    pending: &mut Option<PendingQuestion>,
) -> bool {
    let Some(mut progress) = state.overlays.question.take() else {
        return false;
    };

    let done = handle_progress_key(state, &mut progress, key, pending);

    if !done {
        state.overlays.question = Some(progress);
    }

    done
}

/// Append pasted text to the open question's typed answer, if it is editing one.
pub(crate) fn paste(state: &mut AppState, value: &str) {
    if let Some(progress) = state
        .overlays
        .question
        .as_mut()
        .filter(|progress| progress.is_custom())
    {
        // One splice, like the composer's paste: a large paste must not cost a
        // re-scan of the growing answer per character.
        progress.custom.insert_str(value);
    }
}

/// Route one key to a progress that is not stored on [`AppState`].
///
/// [`crate::run::ask`] answers a single startup question before the session
/// loop exists, so it holds its progress locally and calls this directly.
pub(crate) fn handle_progress_key(
    state: &mut AppState,
    progress: &mut QuestionProgress,
    key: KeyEvent,
    pending: &mut Option<PendingQuestion>,
) -> bool {
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    match key.code {
        KeyCode::Esc => {
            if progress.is_custom() {
                progress.custom_mode = false;

                false
            } else if progress.back() {
                state.set_status("back to the previous question".to_owned());

                false
            } else {
                if let Some(pending) = pending.take() {
                    drop(pending);
                }

                state.set_status("question cancelled".to_owned());

                true
            }
        }
        KeyCode::Left | KeyCode::BackTab => {
            if progress.back() {
                state.set_status("back to the previous question".to_owned());
            }

            false
        }
        KeyCode::Right | KeyCode::Tab => {
            if progress.forward() {
                state.set_status("next question".to_owned());
            }

            false
        }
        KeyCode::Char('t') if !progress.is_custom() && !progress.review() => {
            progress.toggle_custom();
            progress.highlight = progress
                .current()
                .map(|question| question.options.len())
                .unwrap_or(0);

            false
        }
        KeyCode::Enter if progress.review() => match progress.submit_review() {
            Some(answers) => deliver_answers(state, pending, answers),
            None => {
                state.set_status("answer every question first".to_owned());

                false
            }
        },
        KeyCode::Enter if progress.is_custom() && shift => {
            progress.custom.apply(crate::edit::Edit::Newline);
            false
        }
        KeyCode::Enter if progress.is_custom() => match progress.submit_custom() {
            Some(answers) => deliver_answers(state, pending, answers),
            None => false,
        },
        KeyCode::Up if !progress.is_custom() => {
            progress.move_highlight(false);

            false
        }
        KeyCode::Down if !progress.is_custom() => {
            progress.move_highlight(true);

            false
        }
        KeyCode::Enter if !progress.is_custom() => {
            if progress.on_custom_row() {
                progress.toggle_custom();

                return false;
            }

            if progress.on_done_row() {
                return finish_multi_select(state, progress, pending);
            }

            choose_question(state, progress, progress.highlight, pending)
        }
        KeyCode::Char(' ') if !progress.is_custom() && !progress.review() => {
            if progress.on_custom_row() {
                progress.toggle_custom();

                return false;
            }

            if progress.on_done_row() {
                return finish_multi_select(state, progress, pending);
            }

            if progress.is_multi() {
                progress.toggle_option(progress.highlight);
            }

            false
        }
        KeyCode::Char('1') if !progress.is_custom() && !progress.review() && !shift => {
            choose_question(state, progress, 0, pending)
        }
        KeyCode::Char('2') if !progress.is_custom() && !progress.review() && !shift => {
            choose_question(state, progress, 1, pending)
        }
        KeyCode::Char('3') if !progress.is_custom() && !progress.review() && !shift => {
            choose_question(state, progress, 2, pending)
        }
        KeyCode::Char('4') if !progress.is_custom() && !progress.review() && !shift => {
            choose_question(state, progress, 3, pending)
        }
        _ => {
            if progress.is_custom()
                && let Some(edit) = crate::edit::binding(&key)
                && edit != crate::edit::Edit::Newline
            {
                progress.custom.apply(edit);
            }

            false
        }
    }
}

fn choose_question(
    state: &mut AppState,
    progress: &mut QuestionProgress,
    option: usize,
    pending: &mut Option<PendingQuestion>,
) -> bool {
    if progress.is_multi() {
        progress.toggle_option(option);

        return false;
    }

    match progress.choose(option) {
        Some(answers) => deliver_answers(state, pending, answers),
        None => {
            if progress.review() {
                state.set_status("review the answers".to_owned());
            }

            false
        }
    }
}

fn finish_multi_select(
    state: &mut AppState,
    progress: &mut QuestionProgress,
    pending: &mut Option<PendingQuestion>,
) -> bool {
    if progress.checked.is_empty() && progress.custom_draft.is_none() {
        state.set_status("choose at least one option".to_owned());

        return false;
    }

    match progress.done() {
        Some(answers) => deliver_answers(state, pending, answers),
        None => {
            if progress.review() {
                state.set_status("review the answers".to_owned());
            }

            false
        }
    }
}

fn deliver_answers(
    state: &mut AppState,
    pending: &mut Option<PendingQuestion>,
    answers: Vec<QuestionAnswer>,
) -> bool {
    if let Some(pending) = pending.take() {
        let _ = pending.answer(answers);
    }

    state.set_status("question answered".to_owned());

    true
}

#[cfg(test)]
mod tests {
    use dx_core::question::{
        Question, QuestionAnswer, QuestionOption, QuestionOutcome, QuestionRequest, QuestionRouter,
    };

    use super::{QuestionProgress, TuiQuestionRouter};

    fn app_with_custom_answer() -> crate::state::AppState {
        use std::path::PathBuf;

        let mut state = crate::state::AppState::new(crate::state::Header {
            model: "openrouter/test".to_owned(),
            mode: dx_core::policy::Mode::Coding,
            session_id: "session-1".to_owned(),
            project_root: PathBuf::from("/work/project"),
            launch_dir: PathBuf::from("/work/project"),
            version: "0.1.0".to_owned(),
            branch: None,
        });
        let mut progress = QuestionProgress::begin(request());

        progress.toggle_custom();
        state.overlays.question = Some(progress);

        state
    }

    #[test]
    fn a_large_paste_into_the_custom_answer_matches_per_character_insertion() {
        let text = "first line\r\nsecond line\nthird line with héllo\n".repeat(200);
        let mut pasted = app_with_custom_answer();
        let mut typed = app_with_custom_answer();

        super::paste(&mut pasted, &text);

        let progress = typed.overlays.question.as_mut().expect("question");

        for character in text.chars() {
            progress.custom.apply(crate::edit::Edit::Insert(character));
        }

        let pasted = pasted.overlays.question.expect("question").custom;
        let typed = typed.overlays.question.expect("question").custom;

        assert_eq!(pasted.as_str(), typed.as_str());
        assert_eq!(pasted.cursor(), typed.cursor());
    }

    fn request() -> QuestionRequest {
        QuestionRequest {
            questions: vec![Question {
                header: "Scope".to_owned(),
                question: "Which file?".to_owned(),
                options: vec![
                    QuestionOption {
                        label: "a.rs".to_owned(),
                        description: String::new(),
                        preview: None,
                    },
                    QuestionOption {
                        label: "b.rs".to_owned(),
                        description: String::new(),
                        preview: None,
                    },
                ],
                multi_select: false,
            }],
        }
    }

    #[tokio::test]
    async fn questions_round_trip() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
        let router = TuiQuestionRouter::new(sender);

        let pending = tokio::spawn(async move { router.ask(request()).await });
        let question = receiver.recv().await.expect("question");

        assert!(question.answer(vec![QuestionAnswer {
            header: "Scope".to_owned(),
            question: "Which file?".to_owned(),
            selected: vec![0],
            custom: None,
        }]));

        assert!(matches!(
            pending.await.unwrap(),
            QuestionOutcome::Answered(_)
        ));
    }

    #[tokio::test]
    async fn a_missing_ui_is_unavailable() {
        let (sender, receiver) = tokio::sync::mpsc::channel(8);
        drop(receiver);

        let router = TuiQuestionRouter::new(sender);

        assert!(matches!(
            router.ask(request()).await,
            QuestionOutcome::Unavailable(_)
        ));
    }

    #[test]
    fn moving_back_restores_answers_and_custom_drafts() {
        let mut progress = QuestionProgress::begin(two_questions());

        assert!(!progress.back());
        assert!(!progress.forward());

        assert!(progress.choose(0).is_none());
        assert_eq!(progress.index, 1);
        assert_eq!(progress.answers().len(), 1);

        assert!(progress.back());
        assert_eq!(progress.index, 0);
        assert_eq!(progress.highlight, 0);
        assert_eq!(progress.answers().len(), 1);

        assert!(progress.forward());
        assert_eq!(progress.index, 1);

        let mut progress = QuestionProgress::begin(multi_first_questions());

        progress.toggle_option(0);
        progress.toggle_custom();
        progress.custom.set_text("extra");
        progress.submit_custom();
        assert!(progress.done().is_none());
        assert_eq!(progress.index, 1);

        assert!(progress.back());
        assert_eq!(progress.index, 0);
        assert_eq!(progress.checked, vec![0]);
        assert_eq!(progress.custom_draft.as_deref(), Some("extra"));
        assert_eq!(progress.highlight, 0);

        assert!(progress.forward());
        assert_eq!(progress.index, 1);
    }

    #[test]
    fn multi_select_checks_custom_text_and_empty_drafts_are_stored() {
        let mut progress = QuestionProgress::begin(multi_question());

        progress.toggle_option(1);
        progress.toggle_option(0);

        assert_eq!(progress.checked, vec![0, 1]);
        assert_eq!(progress.index, 0);
        assert!(progress.answers().is_empty());

        progress.toggle_option(0);

        assert_eq!(progress.checked, vec![1]);

        let mut progress = QuestionProgress::begin(multi_question());

        assert!(progress.done().is_none());
        assert!(progress.answers().is_empty());

        progress.toggle_option(1);
        progress.toggle_custom();
        progress.custom.set_text("and benches");
        assert!(progress.submit_custom().is_none());
        assert_eq!(progress.custom_draft.as_deref(), Some("and benches"));
        assert!(!progress.is_custom());

        let answers = progress.done().expect("answers");

        assert_eq!(answers[0].selected, vec![1]);
        assert_eq!(answers[0].custom.as_deref(), Some("and benches"));
        assert_eq!(
            answers[0].text(&multi_question().questions[0]),
            "Wide; wrote: and benches"
        );

        let mut progress = QuestionProgress::begin(multi_question());

        progress.toggle_option(0);
        progress.toggle_custom();
        progress.custom.set_text("draft");
        progress.submit_custom();
        progress.toggle_custom();
        progress.custom.clear();
        progress.submit_custom();

        assert!(progress.custom_draft.is_none());
        assert!(progress.done().is_some());
    }

    #[test]
    fn review_and_single_question_submission_finish_the_request() {
        let mut progress = QuestionProgress::begin(two_questions());

        assert!(progress.choose(0).is_none());
        assert_eq!(progress.index, 1);
        assert!(progress.choose(0).is_none());
        assert!(progress.review());
        assert_eq!(progress.index, 2);
        assert_eq!(progress.answers().len(), 2);
        assert_eq!(progress.submit_review().expect("review").len(), 2);

        assert!(progress.back());
        assert_eq!(progress.index, 1);
        assert!(!progress.review());

        let mut progress = QuestionProgress::begin(single_question("Scope", "How wide?", false));

        let answers = progress.choose(1).expect("answers");

        assert_eq!(answers[0].selected, vec![1]);
        assert!(!progress.review());
    }

    fn two_questions() -> dx_core::question::QuestionRequest {
        use dx_core::question::{Question, QuestionOption, QuestionRequest};

        QuestionRequest {
            questions: vec![
                Question {
                    header: "Scope".to_owned(),
                    question: "How wide?".to_owned(),
                    options: vec![
                        QuestionOption {
                            label: "Narrow".to_owned(),
                            description: "one crate".to_owned(),
                            preview: None,
                        },
                        QuestionOption {
                            label: "Wide".to_owned(),
                            description: "workspace".to_owned(),
                            preview: None,
                        },
                    ],
                    multi_select: false,
                },
                Question {
                    header: "Tests".to_owned(),
                    question: "Which suite?".to_owned(),
                    options: vec![QuestionOption {
                        label: "Fast".to_owned(),
                        description: "unit only".to_owned(),
                        preview: None,
                    }],
                    multi_select: false,
                },
            ],
        }
    }

    fn single_question(
        header: &str,
        prompt: &str,
        multi_select: bool,
    ) -> dx_core::question::QuestionRequest {
        use dx_core::question::{Question, QuestionOption, QuestionRequest};

        QuestionRequest {
            questions: vec![Question {
                header: header.to_owned(),
                question: prompt.to_owned(),
                options: vec![
                    QuestionOption {
                        label: "Narrow".to_owned(),
                        description: "one crate".to_owned(),
                        preview: None,
                    },
                    QuestionOption {
                        label: "Wide".to_owned(),
                        description: "workspace".to_owned(),
                        preview: None,
                    },
                ],
                multi_select,
            }],
        }
    }

    fn multi_question() -> dx_core::question::QuestionRequest {
        single_question("Scope", "How wide?", true)
    }

    fn multi_first_questions() -> dx_core::question::QuestionRequest {
        let mut request = two_questions();

        request.questions[0].multi_select = true;
        request
    }
}
