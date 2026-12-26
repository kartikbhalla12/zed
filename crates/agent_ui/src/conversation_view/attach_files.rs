use super::*;
use crate::AttachFiles;
use gpui::AsyncWindowContext;
use project::Worktree;
use workspace::notifications::NotifyTaskExt as _;

impl ThreadView {
    pub(super) fn attach_files(
        &mut self,
        _: &AttachFiles,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.parent_session_id.is_some() {
            cx.propagate();
            return;
        }

        let paths_receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: true,
            multiple: true,
            prompt: Some("Attach".into()),
        });
        let project = self.project.clone();

        cx.spawn_in(window, async move |this, cx| {
            let Some(selected_paths) = paths_receiver
                .await
                .context("the file window closed unexpectedly")?
                .context("could not open the file window")?
            else {
                return Ok(());
            };
            let project = project.upgrade().context("the project was closed")?;

            let mut worktrees = Vec::new();
            let mut project_paths = Vec::new();
            let mut failures = Vec::new();
            for path in selected_paths {
                match resolve_attachment(project.clone(), &path, cx).await {
                    Ok((worktree, project_path)) => {
                        worktrees.push(worktree);
                        project_paths.push(project_path);
                    }
                    Err(error) => failures.push(format!("{} ({error:#})", path.display())),
                }
            }

            if !project_paths.is_empty() {
                this.update_in(cx, |this, window, cx| {
                    // Resolved only now, because opening the file window can end an edit.
                    this.add_paths(project_paths, worktrees, window, cx);
                })?;
            }

            anyhow::ensure!(
                failures.is_empty(),
                "could not attach {}",
                failures.join(", ")
            );
            anyhow::Ok(())
        })
        .detach_and_notify_err(self.workspace.clone(), window, cx);
    }
}

async fn resolve_attachment(
    project: Entity<Project>,
    path: &Path,
    cx: &mut AsyncWindowContext,
) -> Result<(Entity<Worktree>, ProjectPath)> {
    let (worktree, project_path) = cx
        .update(|_, cx| Workspace::project_path_for_path(project, path, false, cx))?
        .await?;

    // Files in ignored folders have no entry until something asks for them, and
    // inserting a mention silently skips paths that have no entry.
    let refresh = worktree.update(cx, |worktree, cx| {
        if worktree.entry_for_path(&project_path.path).is_some() {
            return None;
        }
        Some(match worktree.as_local() {
            Some(local) => local.refresh_entry(project_path.path.clone(), None, cx),
            None => Task::ready(Ok(None)),
        })
    });
    if let Some(refresh) = refresh {
        refresh
            .await?
            .context("the file_scan_exclusions setting hides it")?;
    }

    Ok((worktree, project_path))
}
