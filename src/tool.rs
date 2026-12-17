use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewTool {
    pub directory: PathBuf,
    pub entrypoint: String,
    pub guidelines_dir: Option<PathBuf>,
}

impl ReviewTool {
    pub fn validate(&self) -> Result<()> {
        for dir in std::iter::once(&self.directory).chain(&self.guidelines_dir) {
            ensure!(
                dir.is_absolute()
                    && dir.parent().is_some()
                    && dir.is_dir()
                    && dir.to_str().is_some_and(|text| !text.contains(':')),
                "review_tool requires an absolute directory suitable for a read-only mount: {}",
                dir.display()
            );
        }
        ensure!(
            crate::word(&self.entrypoint) && !matches!(self.entrypoint.as_str(), "." | ".."),
            "review_tool.entrypoint must be a filename, not a path or command"
        );
        let file = self.directory.join(&self.entrypoint);
        let meta = fs::symlink_metadata(&file)
            .with_context(|| format!("missing review tool: {}", file.display()))?;
        ensure!(
            meta.is_file() && meta.permissions().mode() & 0o111 != 0,
            "review tool must be an executable regular file: {}",
            file.display()
        );
        Ok(())
    }

    pub fn mounts(&self) -> Result<Vec<String>> {
        self.validate()?;
        let mut mounts = vec![format!(
            "{}:/work/repo/.agents/skills/aster-code-review:ro",
            self.directory.display()
        )];
        if let Some(dir) = &self.guidelines_dir {
            mounts.push(format!(
                "{}:/opt/review-policy/book/src/to-contribute/coding-guidelines:ro",
                dir.display()
            ));
        }
        Ok(mounts)
    }
}
