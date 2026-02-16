use anyhow::{Result, anyhow};
use collections::HashSet;
use futures::StreamExt;
use git::status::{DiffTreeType, TreeDiffStatus};
use gpui::{
    AsyncWindowContext, Context, Entity, EventEmitter, SharedString, Task, WeakEntity, Window,
};
use language_model::{
    LanguageModelRegistry, LanguageModelRequest, LanguageModelRequestMessage, MessageContent, Role,
};
use project::{Project, ProjectPath};
use util::ResultExt;
use workspace::Workspace;

pub struct ReviewSession {
    diff_source: DiffSource,
    status: ReviewStatus,
    ordered_files: Vec<ReviewFile>,
    current_index: usize,
    visited: HashSet<usize>,
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    _task: Option<Task<()>>,
}

#[derive(Clone, Debug)]
pub enum DiffSource {
    BranchDiff {
        base_branch: SharedString,
        head_branch: SharedString,
    },
}

#[derive(Clone, Debug)]
pub enum ReviewStatus {
    ComputingDiff,
    OrderingFiles,
    Active,
    Completed,
    Error(SharedString),
}

#[derive(Clone, Debug)]
pub struct ReviewFile {
    pub path: ProjectPath,
    pub display_path: SharedString,
    pub change_kind: ReviewFileChangeKind,
}

#[derive(Clone, Debug)]
pub enum ReviewFileChangeKind {
    Added,
    Modified,
    Deleted,
}

pub enum ReviewSessionEvent {
    StatusChanged,
    FileChanged { index: usize },
}

impl EventEmitter<ReviewSessionEvent> for ReviewSession {}

impl ReviewSession {
    pub fn status(&self) -> &ReviewStatus {
        &self.status
    }

    pub fn diff_source(&self) -> &DiffSource {
        &self.diff_source
    }

    pub fn ordered_files(&self) -> &[ReviewFile] {
        &self.ordered_files
    }

    pub fn current_index(&self) -> usize {
        self.current_index
    }

    pub fn is_visited(&self, index: usize) -> bool {
        self.visited.contains(&index)
    }

    pub fn file_count(&self) -> usize {
        self.ordered_files.len()
    }

    pub fn current_file(&self) -> Option<&ReviewFile> {
        self.ordered_files.get(self.current_index)
    }

    pub fn project(&self) -> &Entity<Project> {
        &self.project
    }

    pub fn workspace(&self) -> &WeakEntity<Workspace> {
        &self.workspace
    }

    pub fn start(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut session = Self {
            diff_source: DiffSource::BranchDiff {
                base_branch: SharedString::default(),
                head_branch: SharedString::default(),
            },
            status: ReviewStatus::ComputingDiff,
            ordered_files: Vec::new(),
            current_index: 0,
            visited: HashSet::default(),
            workspace,
            project,
            _task: None,
        };

        let task = window.spawn(cx, {
            let this = cx.weak_entity();
            async move |cx| {
                if let Err(error) = Self::compute_diff(this.clone(), cx).await {
                    this.update(cx, |session, cx| {
                        session.set_status(
                            ReviewStatus::Error(error.to_string().into()),
                            cx,
                        );
                    })
                    .log_err();
                }
            }
        });
        session._task = Some(task);
        session
    }

    async fn compute_diff(
        this: WeakEntity<Self>,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        let (repo, default_branch_receiver, current_branch) =
            this.update(cx, |session, cx| {
                let git_store = session.project.read(cx).git_store().clone();
                let repo = git_store
                    .read(cx)
                    .active_repository()
                    .ok_or_else(|| anyhow!("No active git repository found"))?;

                let receiver = repo.update(cx, |repo, _| repo.default_branch(false));

                let current_branch = repo.read(cx).branch.as_ref().map(|branch| {
                    SharedString::from(branch.name().to_string())
                });

                Ok::<_, anyhow::Error>((repo, receiver, current_branch))
            })??;

        let default_branch = default_branch_receiver.await??.unwrap_or_else(|| {
            log::warn!("Could not detect default branch, falling back to \"main\"");
            SharedString::from("main")
        });

        let current_branch =
            current_branch.ok_or_else(|| anyhow!("Not on a branch (detached HEAD)"))?;

        if current_branch.as_ref() == default_branch.as_ref() {
            return Err(anyhow!(
                "Already on the default branch ({}). Switch to a feature branch first.",
                default_branch
            ));
        }

        this.update(cx, |session, cx| {
            session.diff_source = DiffSource::BranchDiff {
                base_branch: default_branch.clone(),
                head_branch: current_branch.clone(),
            };
            cx.notify();
        })?;

        let tree_diff_receiver = this.update(cx, |_session, cx| {
            repo.update(cx, |repo, cx| {
                repo.diff_tree(
                    DiffTreeType::MergeBase {
                        base: default_branch.clone(),
                        head: "HEAD".into(),
                    },
                    cx,
                )
            })
        })?;
        let tree_diff = tree_diff_receiver.await??;

        let changed_files = this.update(cx, |session, cx| {
            let git_store = session.project.read(cx).git_store().clone();
            let active_repo = git_store.read(cx).active_repository();

            let mut files = Vec::new();
            if let Some(active_repo) = active_repo {
                for (repo_path, status) in &tree_diff.entries {
                    let change_kind = match status {
                        TreeDiffStatus::Added => ReviewFileChangeKind::Added,
                        TreeDiffStatus::Modified { .. } => ReviewFileChangeKind::Modified,
                        TreeDiffStatus::Deleted { .. } => ReviewFileChangeKind::Deleted,
                    };

                    if let Some(project_path) =
                        active_repo.read(cx).repo_path_to_project_path(repo_path, cx)
                    {
                        let display_path: SharedString =
                            SharedString::from(project_path.path.as_unix_str().to_string());
                        files.push(ReviewFile {
                            path: project_path,
                            display_path,
                            change_kind,
                        });
                    }
                }
            }

            files.sort_by(|a, b| a.display_path.cmp(&b.display_path));
            files
        })?;

        if changed_files.is_empty() {
            return Err(anyhow!(
                "No changed files found between {} and {}",
                default_branch,
                current_branch
            ));
        }

        this.update(cx, |session, cx| {
            session.ordered_files = changed_files;
            session.set_status(ReviewStatus::OrderingFiles, cx);
        })?;

        Self::order_files_with_llm(this.clone(), cx).await?;

        Ok(())
    }

    async fn order_files_with_llm(
        this: WeakEntity<Self>,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        let (file_descriptions, file_paths) = this.update(cx, |session, _| {
            let descriptions: Vec<String> = session
                .ordered_files
                .iter()
                .map(|f| {
                    let kind = match &f.change_kind {
                        ReviewFileChangeKind::Added => "Added",
                        ReviewFileChangeKind::Modified => "Modified",
                        ReviewFileChangeKind::Deleted => "Deleted",
                    };
                    format!("- {} ({})", f.display_path, kind)
                })
                .collect();

            let paths: Vec<String> = session
                .ordered_files
                .iter()
                .map(|f| f.display_path.to_string())
                .collect();

            (descriptions.join("\n"), paths)
        })?;

        let prompt = format!(
            "Order these changed files by data transformation chain for code review.\n\
             Start from where data enters the system, follow through transformations,\n\
             and end at the output/consumer layer.\n\n\
             Return ONLY a JSON array of file paths in review order. Example:\n\
             [\"src/api/handler.rs\", \"src/service/processor.rs\", \"src/db/repository.rs\"]\n\n\
             Changed files:\n{}",
            file_descriptions
        );

        let request = LanguageModelRequest {
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text(prompt)],
                cache: false,
                reasoning_details: None,
            }],
            temperature: Some(0.0),
            ..Default::default()
        };

        let text_stream = cx.update(|_, cx| {
            let configured_model = LanguageModelRegistry::read_global(cx)
                .default_model()
                .ok_or_else(|| {
                    anyhow!(
                        "No language model configured. \
                         Please configure an LLM provider in Zed settings."
                    )
                })?;
            let async_cx = cx.to_async();
            Ok::<_, anyhow::Error>(configured_model.model.stream_completion_text(request, &async_cx))
        })??;

        let text_stream_result = text_stream.await;
        let mut full_response = String::new();

        match text_stream_result {
            Ok(mut stream) => {
                let timeout = cx
                    .background_executor()
                    .timer(std::time::Duration::from_secs(30));
                futures::pin_mut!(timeout);

                loop {
                    let next_chunk =
                        futures::future::select(stream.stream.next(), &mut timeout).await;

                    match next_chunk {
                        futures::future::Either::Left((Some(Ok(chunk)), _)) => {
                            full_response.push_str(&chunk);
                        }
                        futures::future::Either::Left((Some(Err(error)), _)) => {
                            log::warn!("LLM ordering request failed: {}", error);
                            break;
                        }
                        futures::future::Either::Left((None, _)) => break,
                        futures::future::Either::Right(_) => {
                            log::warn!(
                                "LLM ordering request timed out after 30s, using alphabetical order"
                            );
                            break;
                        }
                    }
                }
            }
            Err(error) => {
                log::warn!("LLM ordering request failed to start: {}", error);
            }
        }

        let ordered_paths = Self::parse_llm_response(&full_response, &file_paths);

        this.update(cx, |session, cx| {
            session.reorder_files(&ordered_paths);
            session.set_status(ReviewStatus::Active, cx);
            session.visited.insert(0);
            cx.emit(ReviewSessionEvent::FileChanged { index: 0 });
        })?;

        Ok(())
    }

    fn parse_llm_response(response: &str, known_paths: &[String]) -> Vec<String> {
        if let Some(ordered) = Self::try_parse_json_array(response, known_paths) {
            log::info!("LLM ordering: parsed via JSON array");
            return ordered;
        }

        if let Some(ordered) = Self::try_parse_line_by_line(response, known_paths) {
            log::info!("LLM ordering: parsed via line extraction");
            return ordered;
        }

        log::info!("LLM ordering: falling back to alphabetical order");
        known_paths.to_vec()
    }

    fn try_parse_json_array(response: &str, known_paths: &[String]) -> Option<Vec<String>> {
        let start = response.find('[')?;
        let end = response.rfind(']')? + 1;
        let json_str = &response[start..end];

        let parsed: Vec<String> = serde_json::from_str(json_str).ok()?;
        Some(Self::reconcile_paths(parsed, known_paths))
    }

    fn try_parse_line_by_line(response: &str, known_paths: &[String]) -> Option<Vec<String>> {
        let known_set: HashSet<&str> = known_paths.iter().map(|p| p.as_str()).collect();
        let mut found = Vec::new();

        for line in response.lines() {
            let trimmed = line
                .trim()
                .trim_start_matches('-')
                .trim_start_matches("* ")
                .trim();
            let trimmed = trimmed
                .trim_start_matches('"')
                .trim_end_matches('"')
                .trim_end_matches(',');
            if known_set.contains(trimmed) {
                found.push(trimmed.to_string());
            }
        }

        if found.is_empty() {
            return None;
        }

        Some(Self::reconcile_paths(found, known_paths))
    }

    fn reconcile_paths(llm_order: Vec<String>, known_paths: &[String]) -> Vec<String> {
        let known_set: HashSet<&str> = known_paths.iter().map(|p| p.as_str()).collect();
        let mut seen = HashSet::default();
        let mut result = Vec::new();

        for path in &llm_order {
            let normalized = path.trim_start_matches('/').trim_start_matches("./");
            if known_set.contains(normalized) && seen.insert(normalized.to_string()) {
                result.push(normalized.to_string());
            } else if !known_set.contains(normalized) {
                log::warn!("LLM hallucinated path: {}", path);
            }
        }

        let mut missing: Vec<&String> = known_paths
            .iter()
            .filter(|p| !seen.contains(p.as_str()))
            .collect();
        missing.sort();
        for path in missing {
            result.push(path.clone());
        }

        result
    }

    fn reorder_files(&mut self, ordered_paths: &[String]) {
        let path_to_index: std::collections::HashMap<&str, usize> = ordered_paths
            .iter()
            .enumerate()
            .map(|(i, p)| (p.as_str(), i))
            .collect();

        self.ordered_files.sort_by_key(|f| {
            path_to_index
                .get(f.display_path.as_ref())
                .copied()
                .unwrap_or(usize::MAX)
        });
    }

    fn set_status(&mut self, status: ReviewStatus, cx: &mut Context<Self>) {
        self.status = status;
        cx.emit(ReviewSessionEvent::StatusChanged);
        cx.notify();
    }

    pub fn next(&mut self, cx: &mut Context<Self>) {
        if self.current_index + 1 < self.ordered_files.len() {
            self.current_index += 1;
            self.visited.insert(self.current_index);
            cx.emit(ReviewSessionEvent::FileChanged {
                index: self.current_index,
            });
            cx.notify();
        }
    }

    pub fn prev(&mut self, cx: &mut Context<Self>) {
        if self.current_index > 0 {
            self.current_index -= 1;
            self.visited.insert(self.current_index);
            cx.emit(ReviewSessionEvent::FileChanged {
                index: self.current_index,
            });
            cx.notify();
        }
    }

    pub fn go_to(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.ordered_files.len() {
            self.current_index = index;
            self.visited.insert(index);
            cx.emit(ReviewSessionEvent::FileChanged { index });
            cx.notify();
        }
    }

    pub fn end_review(&mut self, cx: &mut Context<Self>) {
        self.set_status(ReviewStatus::Completed, cx);
    }

    pub fn current_file_context(&self) -> Option<String> {
        let file = self.current_file()?;
        let kind = match &file.change_kind {
            ReviewFileChangeKind::Added => "Added",
            ReviewFileChangeKind::Modified => "Modified",
            ReviewFileChangeKind::Deleted => "Deleted",
        };
        Some(format!(
            "[Code Review Context]\nReviewing file {} of {}: {} ({})",
            self.current_index + 1,
            self.ordered_files.len(),
            file.display_path,
            kind,
        ))
    }
}
