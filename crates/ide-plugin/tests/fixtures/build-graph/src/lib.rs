use openidea_plugin::{ArtifactEntry, DependencyStatus, Error, Invocation, Plugin, register_plugin};

#[derive(Default)]
struct BuildGraph;

impl Plugin for BuildGraph {
    fn run_command(&mut self, id: &str, inv: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
        match id {
            "dependencies" => self.dependencies(inv, arg),
            "artifacts" => self.artifacts(inv),
            "artifact-entries" => self.artifact_entries(inv, arg),
            "artifact-entries-of" => self.artifact_entries_of(inv, arg),
            _ => Err(Error::NotFound(id.into())),
        }
    }
}

impl BuildGraph {
    /// The Maven / Gradle graph, one line per node:
    /// `parent group:artifact:version scope status requested`.
    fn dependencies(&self, inv: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
        let project = inv.project().ok_or("no project")?;
        let lines: Vec<String> = project
            .build_dependencies(arg.filter(|m| !m.is_empty()))?
            .into_iter()
            .map(|n| {
                let status = match n.status {
                    DependencyStatus::Resolved => "resolved",
                    DependencyStatus::OmittedForConflict => "conflict",
                    DependencyStatus::OmittedForDuplicate => "duplicate",
                    DependencyStatus::VersionManaged => "managed",
                };
                let parent = n.parent.map_or("-".into(), |p| p.to_string());
                let requested = n.requested_version.unwrap_or_else(|| "-".into());
                format!("{parent} {}:{}:{} {} {status} {requested}", n.group, n.artifact, n.version, n.scope)
            })
            .collect();
        Ok(Some(lines.join("\n")))
    }

    /// The resolved jars, one line per jar: `path stamp`.
    fn artifacts(&self, inv: &Invocation) -> Result<Option<String>, Error> {
        let project = inv.project().ok_or("no project")?;
        let lines: Vec<String> =
            project.build_artifacts()?.into_iter().map(|a| format!("{} {}", a.path, a.stamp)).collect();
        Ok(Some(lines.join("\n")))
    }

    /// The entries of every resolved jar whose entry path matches the glob
    /// (the argument; `**/*.xml` by default).
    fn artifact_entries(&self, inv: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
        let project = inv.project().ok_or("no project")?;
        let glob = arg.filter(|g| !g.is_empty()).unwrap_or("**/*.xml");
        let artifacts: Vec<String> = project.build_artifacts()?.into_iter().map(|a| a.path).collect();
        let entries = project.build_artifact_entries(&artifacts, glob, 100)?;
        Ok(Some(entries.iter().map(entry_line).collect::<Vec<_>>().join("\n")))
    }

    /// The entries of one jar (the argument), whatever its entry path is.
    fn artifact_entries_of(&self, inv: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
        let project = inv.project().ok_or("no project")?;
        let path = arg.filter(|p| !p.is_empty()).ok_or("no jar")?;
        let entries = project.build_artifact_entries(&[path.to_string()], "**/*", 100)?;
        Ok(Some(entries.iter().map(entry_line).collect::<Vec<_>>().join("\n")))
    }
}

/// One entry per line: `jar entry text`, the text on one line and `-` for a
/// binary entry.
fn entry_line(entry: &ArtifactEntry) -> String {
    let text = entry.text.as_deref().map(|t| t.replace('\n', "\\n")).unwrap_or_else(|| "-".to_string());
    format!("{} {} {}", entry.artifact_path, entry.entry_path, text)
}

register_plugin!(BuildGraph);
