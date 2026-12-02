//! API 1.20: text search over the XML entries of the project's resolved
//! dependency jars.

use openidea_plugin::mock::MockHost;
use openidea_plugin::{Error, TextQuery, TextSearch};

fn project() -> openidea_plugin::Project {
    openidea_plugin::host::projects().unwrap().into_iter().next().expect("the mock project")
}

#[test]
fn classpath_text_search_uses_the_query_and_limit() {
    let mock = MockHost::install().with_capabilities(&["project.read", "build.read"]);
    mock.set_project_root(Some("/p"));
    mock.on_classpath_search(|query, limit| {
        assert_eq!(query.pattern, "com.acme.UserMapper");
        assert_eq!(limit, 3);
        Ok(TextSearch {
            matches: vec![openidea_plugin::TextMatch {
                location: openidea_plugin::Location {
                    path: "/m2/a.jar!/com/acme/UserMapper.xml".into(),
                    range: openidea_plugin::Range::default(),
                },
                line: "<mapper namespace=\"com.acme.UserMapper\"/>".into(),
            }],
            limit_hit: true,
        })
    });

    let found = project()
        .search_classpath_text(&TextQuery { pattern: "com.acme.UserMapper".into(), ..TextQuery::default() }, 3)
        .unwrap();
    assert_eq!(found.matches.len(), 1);
    assert_eq!(found.matches[0].location.path, "/m2/a.jar!/com/acme/UserMapper.xml");
    assert!(found.limit_hit);
}

#[test]
fn classpath_text_search_needs_the_build_grant() {
    let mock = MockHost::install().with_capabilities(&["project.read"]);
    mock.set_project_root(Some("/p"));
    assert!(matches!(project().search_classpath_text(&TextQuery::default(), 10), Err(Error::Denied(_))));
}
