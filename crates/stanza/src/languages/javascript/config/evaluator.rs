use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use super::coverage::Target;
use super::data::{Data, Mirror};
use super::evaluate::Value;
use super::family::{Decision, READERS};
use super::find::Manifests;
use super::layers::Config;
use crate::directories::Directories;

#[derive(Default)]
struct Evaluator {
    config: Config,
    mirrored: HashMap<usize, (Value, Data)>,
    own: Weak<Mutex<Evaluator>>,
}

// SAFETY: reached only through its lock or by the drop of its last handle, which is exclusive, every operation returns owned copies, nothing in the Rc graph points at thread-local state, and the config ASTs it reaches sit in arenas that are never freed and that nothing allocates into or writes after parsing.
unsafe impl Send for Evaluator {}

pub struct Shared(Arc<Mutex<Evaluator>>);

impl Shared {
    pub fn new(manifests: Arc<Manifests>) -> Self {
        Self(Arc::new_cyclic(|own| {
            let mut evaluator = Evaluator {
                own: own.clone(),
                ..Evaluator::default()
            };

            evaluator.config.session.manifests = manifests;
            Mutex::new(evaluator)
        }))
    }
}

pub struct Origin {
    evaluator: Weak<Mutex<Evaluator>>,
    address: usize,
}

fn evaluated<R: Send>(
    evaluator: &Mutex<Evaluator>,
    work: impl FnOnce(&mut Evaluator) -> R + Send,
) -> R {
    work(&mut evaluator.lock().unwrap_or_else(PoisonError::into_inner))
}

impl Evaluator {
    fn mirror(&mut self, value: &Value) -> Data {
        let address = match value {
            Value::Undefined => return Data::Undefined,
            Value::Null => return Data::Null,
            Value::Bool(value) => return Data::Bool(*value),
            Value::Number(value) => return Data::Number(*value),
            Value::String(text) => return Data::String(Arc::from(&**text)),
            Value::Unknown => return Data::Unknown,
            Value::Array(items) => Rc::as_ptr(items).addr(),
            Value::Object(object) => Rc::as_ptr(object).addr(),
        };

        if let Some((_, known)) = self.mirrored.get(&address) {
            return known.clone();
        }

        let data = match value {
            Value::Array(items) => Data::Array(Arc::new(
                items.iter().map(|item| self.mirror(item)).collect(),
            )),
            Value::Object(object) => Data::Object(Arc::new(Mirror::lazy(
                Origin {
                    evaluator: self.own.clone(),
                    address,
                },
                object.answers_every_key(),
                object.keys(),
            ))),
            _ => unreachable!("scalars return above"),
        };

        self.mirrored.insert(address, (value.clone(), data.clone()));
        data
    }
}

impl Origin {
    pub fn force(&self, key: &str) -> Data {
        let evaluator = self
            .evaluator
            .upgrade()
            .expect("a lazy mirror is forced within its session");

        evaluated(&evaluator, |evaluator| {
            let Some((Value::Object(object), _)) = evaluator.mirrored.get(&self.address) else {
                unreachable!("a lazy mirror's address maps to its object")
            };

            let value = object.get(&evaluator.config.session, key);
            evaluator.mirror(&value)
        })
    }
}

pub fn decisions(
    target: &Target,
    directories: &Directories,
    shared: &Shared,
) -> (Vec<Decision>, bool) {
    evaluated(&shared.0, |evaluator| {
        let config = &evaluator.config;
        config.varies.set(false);
        let decisions = READERS
            .into_iter()
            .filter_map(|reader| reader.decide(config, target, directories))
            .collect();

        (decisions, config.varies.get())
    })
}

pub fn exported_default(file: &str, shared: &Shared) -> Data {
    evaluated(&shared.0, |evaluator| {
        let session = &evaluator.config.session;
        session.depth.begin_root(file);
        let value = session.exported(file, "default", &Rc::default());

        evaluator.mirror(&value)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::languages::javascript::config::data::property;

    #[test]
    fn mirrors_keep_one_view_per_value() {
        let objects = (0..1000)
            .map(|index| format!("{{ index: {index} }}"))
            .collect::<Vec<_>>()
            .join(", ");

        let root = super::super::tests::dir_with(&[
            (
                "shared.mjs",
                "const shared = { printWidth: 91, tabWidth: 3 };\nexport default { one: shared, two: shared };\n",
            ),
            ("many.mjs", &format!("export default [{objects}];\n")),
        ]);

        let evaluator = Shared::new(Arc::default());
        let shared = || exported_default(&root.join("shared.mjs"), &evaluator);
        let mirror = |key| match property(&shared(), key) {
            Data::Object(mirror) => mirror,
            other => panic!("{key} mirrors as {other:?}"),
        };

        let number = |mirror: &Mirror, key| match mirror.get(key) {
            Data::Number(number) => number,
            other => panic!("{key} mirrors as {other:?}"),
        };

        let one = mirror("one");
        assert!(Arc::ptr_eq(&one, &mirror("two")));
        assert_eq!(number(&one, "printWidth"), 91.0);

        let Data::Array(many) = exported_default(&root.join("many.mjs"), &evaluator) else {
            panic!("many.mjs mirrors as no array");
        };

        assert_eq!(many.len(), 1000);
        assert!(Arc::ptr_eq(&one, &mirror("one")));
        assert_eq!(number(&one, "printWidth"), 91.0);
        assert_eq!(number(&one, "tabWidth"), 3.0);
    }

    #[test]
    fn a_mirrored_array_outlives_its_source() {
        let mut evaluator = Evaluator::default();
        let items = Rc::new(vec![Value::Number(1.0)]);
        let source = Rc::downgrade(&items);

        evaluator.mirror(&Value::Array(items));

        assert!(source.upgrade().is_some());
    }
}
