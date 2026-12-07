use openidea_plugin::{Error, Invocation, Plugin, TextQuery, register_plugin};

#[derive(Default)]
struct BuildGraphSearch;

impl Plugin for BuildGraphSearch {
    fn run_command(&mut self, id: &str, inv: &Invocation, _arg: Option<&str>) -> Result<Option<String>, Error> {
        if id != "classpath-search" {
            return Err(Error::NotFound(id.into()));
        }
        let project = inv.project().ok_or("no project")?;
        let found = project.search_classpath_text(&TextQuery { pattern: "needle".into(), ..TextQuery::default() }, 10)?;
        Ok(Some(found.matches.len().to_string()))
    }
}

register_plugin!(BuildGraphSearch);
