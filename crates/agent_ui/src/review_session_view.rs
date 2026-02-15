use gpui::{
    div, prelude::*, App, Entity, IntoElement, SharedString, Styled, Window,
};
use ui::{prelude::*, Button, ButtonCommon, ButtonStyle, Icon, IconName, Label};

use crate::review_session::{
    DiffSource, ReviewFile, ReviewFileChangeKind, ReviewSession, ReviewStatus,
};

#[derive(IntoElement)]
pub struct ReviewSessionView {
    session: Entity<ReviewSession>,
}

impl ReviewSessionView {
    pub fn new(session: Entity<ReviewSession>) -> Self {
        Self { session }
    }
}

impl RenderOnce for ReviewSessionView {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let session = self.session.read(cx);
        let status = session.status().clone();

        div()
            .w_full()
            .p_2()
            .flex()
            .flex_col()
            .gap_1()
            .child(self.render_header(session))
            .child(match &status {
                ReviewStatus::ComputingDiff => {
                    self.render_loading("Computing diff...").into_any_element()
                }
                ReviewStatus::OrderingFiles => {
                    self.render_loading("Ordering files with LLM...").into_any_element()
                }
                ReviewStatus::Active => self.render_file_list(session).into_any_element(),
                ReviewStatus::Completed => self.render_completed().into_any_element(),
                ReviewStatus::Error(message) => {
                    self.render_error(message.clone()).into_any_element()
                }
            })
    }
}

impl ReviewSessionView {
    fn render_header(&self, session: &ReviewSession) -> impl IntoElement {
        let header_text = match session.diff_source() {
            DiffSource::BranchDiff {
                base_branch,
                head_branch,
            } => {
                if head_branch.is_empty() {
                    "Review".into()
                } else {
                    format!(
                        "Review: {} -> {} ({} files)",
                        head_branch,
                        base_branch,
                        session.file_count()
                    )
                }
            }
        };

        let session = self.session.clone();
        div()
            .w_full()
            .px_2()
            .py_1()
            .flex()
            .items_center()
            .justify_between()
            .child(
                Label::new(header_text)
                    .size(LabelSize::Small)
                    .color(Color::Default),
            )
            .child(
                Button::new("end_review", "End Review")
                    .style(ButtonStyle::Subtle)
                    .on_click(move |_event, _window, cx| {
                        session.update(cx, |session, cx| session.end_review(cx));
                    }),
            )
    }

    fn render_loading(&self, message: &str) -> impl IntoElement {
        div()
            .w_full()
            .px_2()
            .py_4()
            .flex()
            .items_center()
            .justify_center()
            .child(Label::new(message.to_string()).color(Color::Muted))
    }

    fn render_completed(&self) -> impl IntoElement {
        div()
            .w_full()
            .px_2()
            .py_4()
            .flex()
            .items_center()
            .justify_center()
            .child(Label::new("Review complete").color(Color::Muted))
    }

    fn render_error(&self, message: SharedString) -> impl IntoElement {
        div()
            .w_full()
            .px_2()
            .py_2()
            .flex()
            .flex_col()
            .gap_1()
            .child(Label::new(message.to_string()).color(Color::Error))
    }

    fn render_file_list(&self, session: &ReviewSession) -> impl IntoElement {
        let current_index = session.current_index();
        let file_count = session.file_count();

        let mut file_items: Vec<AnyElement> = Vec::new();
        for (index, file) in session.ordered_files().iter().enumerate() {
            let is_current = index == current_index;
            let is_visited = session.is_visited(index);
            file_items.push(self.render_file_item(file, index, is_current, is_visited).into_any_element());
        }

        let progress_text = format!("File {} of {}", current_index + 1, file_count);

        let prev_session = self.session.clone();
        let next_session = self.session.clone();

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_0p5()
            .children(file_items)
            .child(
                div()
                    .w_full()
                    .px_2()
                    .py_1()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        Label::new(progress_text)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .child(
                                Button::new("prev_file", "Prev")
                                    .style(ButtonStyle::Subtle)
                                    .disabled(current_index == 0)
                                    .on_click(move |_event, _window, cx| {
                                        prev_session.update(cx, |session, cx| session.prev(cx));
                                    }),
                            )
                            .child(
                                Button::new("next_file", "Next")
                                    .style(ButtonStyle::Subtle)
                                    .disabled(current_index + 1 >= file_count)
                                    .on_click(move |_event, _window, cx| {
                                        next_session.update(cx, |session, cx| session.next(cx));
                                    }),
                            ),
                    ),
            )
    }

    fn render_file_item(
        &self,
        file: &ReviewFile,
        index: usize,
        is_current: bool,
        is_visited: bool,
    ) -> impl IntoElement {
        let change_icon = match &file.change_kind {
            ReviewFileChangeKind::Added => IconName::Plus,
            ReviewFileChangeKind::Modified => IconName::Pencil,
            ReviewFileChangeKind::Deleted => IconName::Trash,
        };

        let change_color = match &file.change_kind {
            ReviewFileChangeKind::Added => Color::Created,
            ReviewFileChangeKind::Modified => Color::Modified,
            ReviewFileChangeKind::Deleted => Color::Deleted,
        };

        let text_color = if is_current {
            Color::Default
        } else if is_visited {
            Color::Muted
        } else {
            Color::Default
        };

        let session = self.session.clone();
        div()
            .id(SharedString::from(format!("review-file-{}", index)))
            .w_full()
            .px_2()
            .py_0p5()
            .flex()
            .items_center()
            .gap_1()
            .rounded_md()
            .cursor_pointer()
            .when(is_current, |el| el.bg(gpui::hsla(0.0, 0.0, 0.5, 0.1)))
            .hover(|el| el.bg(gpui::hsla(0.0, 0.0, 0.5, 0.05)))
            .on_click(move |_event, _window, cx| {
                session.update(cx, |session, cx| session.go_to(index, cx));
            })
            .child(Icon::new(change_icon).size(IconSize::Small).color(change_color))
            .child(
                Label::new(file.display_path.clone())
                    .size(LabelSize::Small)
                    .color(text_color),
            )
            .when(is_current, |el| {
                el.child(
                    Label::new("current")
                        .size(LabelSize::XSmall)
                        .color(Color::Accent),
                )
            })
    }
}
