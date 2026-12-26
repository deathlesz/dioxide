use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use dx_core::policy::Mode;
use dx_openai::test_support::{FakeServer, Reply, sse_frame};
use dx_session::{
    OpenOptions, OpenTarget, Services,
    config::{self, ConfigPaths, EnvSource, ProjectConfigSnapshot},
    instructions, root,
    state::StatePaths,
    trust::ProjectTrust,
};
use serde_json::{Value, json};

fn reply(delta: Value, finish: &str) -> Reply {
    let chunks = [
        json!({"index":0,"delta":delta}),
        json!({"index":0,"delta":{},"finish_reason":finish}),
    ]
    .map(|choice| sse_frame(&json!({"id":"gen-1","choices":[choice]}).to_string()));
    Reply::sse(vec![
        format!("{}{}", chunks.concat(), sse_frame("[DONE]")).into_bytes(),
    ])
}

pub fn text(answer: &str) -> Reply {
    reply(json!({"content":answer}), "stop")
}

pub struct Project {
    pub server: FakeServer,
    path: PathBuf,
    env: EnvSource,
}

impl Project {
    pub async fn new(base: &Path, tag: &str, replies: Vec<Reply>) -> Self {
        let path = base.join(tag);
        fs::create_dir(&path).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&path)
                .status()
                .unwrap()
                .success()
        );
        fs::write(path.join("AGENTS.md"), format!("{tag}-instructions")).unwrap();
        fs::write(path.join("sample.txt"), format!("{tag}-bytes")).unwrap();

        let read = reply(
            json!({"tool_calls":[{"index":0,"id":"read","function":{"name":"read_file","arguments":json!({"path":"sample.txt"}).to_string()}}]}),
            "tool_calls",
        );
        let models = Reply::json(r#"{"data":[{"model_group":"vendor/model-a"}]}"#);
        let server = FakeServer::start([models, read].into_iter().chain(replies).collect()).await;
        let env = EnvSource::Map(BTreeMap::from([
            ("LITELLM_API_KEY".into(), "test-key".into()),
            ("LITELLM_BASE_URL".into(), server.base_url()),
            (
                "XDG_STATE_HOME".into(),
                base.join("state").to_str().unwrap().into(),
            ),
        ]));
        Self { path, env, server }
    }

    pub fn options(&self, target: OpenTarget) -> OpenOptions {
        let config_paths = ConfigPaths {
            system: vec![],
            system_dirs: vec![],
            user: self.path.join("user.toml"),
            project: self.path.join("project.toml"),
            explicit: None,
        };
        let root = root::discover(&self.path).unwrap();
        assert_eq!(root.source, root::RootSource::Git);
        let mut settings = config::resolve(
            root,
            self.path.clone(),
            &config_paths,
            &Default::default(),
            &self.env,
            false,
            (
                &ProjectConfigSnapshot::load(&config_paths.project).unwrap(),
                ProjectTrust::Restricted,
            ),
        )
        .unwrap();
        settings.model = Some("litellm:vendor/model-a".into());
        settings.mode = Mode::Coding;
        OpenOptions {
            settings,
            paths: StatePaths::discover(&self.env).unwrap(),
            target,
            explicit_model: true,
            explicit_mode: true,
            remember_model: false,
            capabilities: Default::default(),
            services: Services {
                auth_sources: Default::default(),
                catalog: None,
                instructions: instructions::load(&self.path, &self.path, &self.env).unwrap(),
            },
        }
    }
}
