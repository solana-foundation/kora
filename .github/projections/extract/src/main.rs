mod fee_payer_policy;
mod operator_surface;
mod source;

use std::{collections::BTreeMap, fs, io::Read, path::PathBuf, sync::OnceLock};

use serde_json::{Value, json};

static PROJECTION: OnceLock<String> = OnceLock::new();

pub fn fail(message: &str) -> ! {
    eprintln!("{}: {message}", PROJECTION.get().map_or("kora-projections", String::as_str));
    std::process::exit(1)
}

pub struct Request {
    root: PathBuf,
    files: Vec<String>,
}

impl Request {
    fn load() -> Self {
        let mut input = String::new();
        std::io::stdin()
            .read_to_string(&mut input)
            .unwrap_or_else(|error| fail(&format!("reading the request: {error}")));
        let request: Value = serde_json::from_str(&input)
            .unwrap_or_else(|error| fail(&format!("parsing the request: {error}")));
        let repository = &request["repository"];
        let root =
            repository["root"].as_str().unwrap_or_else(|| fail("request has no repository.root"));
        let list = repository["files"]["file"]
            .as_str()
            .unwrap_or_else(|| fail("request has no repository.files.file"));
        let listing =
            fs::read_to_string(list).unwrap_or_else(|error| fail(&format!("{list}: {error}")));
        let mut files: Vec<String> = serde_json::from_str(&listing)
            .unwrap_or_else(|error| fail(&format!("{list}: {error}")));
        files.sort();
        Self { root: root.into(), files }
    }

    pub fn files(&self) -> &[String] {
        &self.files
    }

    pub fn has(&self, path: &str) -> bool {
        self.files.binary_search_by(|file| file.as_str().cmp(path)).is_ok()
    }

    pub fn read(&self, path: &str) -> String {
        fs::read_to_string(self.root.join(path))
            .unwrap_or_else(|error| fail(&format!("{path}: {error}")))
    }
}

#[derive(Default)]
pub struct Extraction {
    entities: BTreeMap<String, Value>,
    relationships: BTreeMap<String, Value>,
}

impl Extraction {
    pub fn has(&self, id: &str) -> bool {
        self.entities.contains_key(id)
    }

    pub fn data(&self, id: &str) -> Option<&Value> {
        self.entities.get(id).map(|entity| &entity["data"])
    }

    pub fn data_mut(&mut self, id: &str) -> &mut Value {
        match self.entities.get_mut(id) {
            Some(entity) => &mut entity["data"],
            None => fail(&format!("no entity {id}")),
        }
    }

    pub fn entity(
        &mut self,
        id: &str,
        kind: &str,
        label: &str,
        data: Value,
        evidence: Option<Value>,
    ) {
        if self.has(id) {
            fail(&format!("duplicate id {id}"));
        }
        let mut entity = json!({"id": id, "kind": kind, "label": label, "data": data});
        if let Some(evidence) = evidence {
            entity["evidence"] = json!([evidence]);
        }
        self.entities.insert(id.to_string(), entity);
    }

    pub fn relate(&mut self, kind: &str, from: &str, to: &str) {
        let id = format!("{kind}:{from}->{to}");
        let relationship = json!({"id": id, "kind": kind, "from": from, "to": to});
        if self.relationships.insert(id.clone(), relationship).is_some() {
            fail(&format!("duplicate id {id}"));
        }
    }

    pub fn finish(self) -> Value {
        json!({
            "protocolVersion": 0,
            "schema": "api/v0",
            "entities": self.entities.into_values().collect::<Vec<_>>(),
            "relationships": self.relationships.into_values().collect::<Vec<_>>(),
        })
    }
}

pub fn absent(path: &str) -> Value {
    let mut output = Extraction::default().finish();
    output["presence"] = json!("absent");
    output["missingInputs"] = json!([path]);
    output
}

pub fn evidence(source: &str, line: Option<usize>) -> Value {
    match line {
        Some(line) => json!({"kind": "file", "source": source, "location": {"line": line}}),
        None => json!({"kind": "file", "source": source}),
    }
}

fn main() {
    let projection = std::env::args().nth(1).unwrap_or_default();
    PROJECTION.get_or_init(|| projection.clone());
    let request = Request::load();
    let output = match projection.as_str() {
        "fee-payer-policy" => fee_payer_policy::extract(&request),
        "operator-surface" => operator_surface::extract(&request),
        _ => fail("expected fee-payer-policy or operator-surface as the first argument"),
    };
    println!("{output}");
}
