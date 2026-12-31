// NamespaceWrapper

use super::*;

#[derive(Clone)]
pub struct NamespaceWrapper {
    pub namespace: String,
    pub db: Rc<MoonrakerDatabase>,
    pub parse_keys: bool,
}

impl NamespaceWrapper {
    pub(super) fn key(&self, key: &str) -> Value {
        if self.parse_keys {
            Value::String(key.to_string())
        } else {
            json!([key])
        }
    }

    // On the database's thread

    pub fn insert(&self, key: &str, value: Value) -> DbResult<()> {
        self.db.insert_item(&self.namespace, &self.key(key), value)
    }

    pub fn get(&self, key: &str, default: Value) -> DbResult<Value> {
        self.db.get_item(&self.namespace, Some(&self.key(key)), Some(default))
    }

    pub fn get_strict(&self, key: &str) -> DbResult<Value> {
        self.db.get_item(&self.namespace, Some(&self.key(key)), None)
    }

    /// Removes a key and gives its value, null when it isn't there
    pub fn pop(&self, key: &str) -> DbResult<Value> {
        let (ns, key) = (self.namespace.clone(), self.key(key));
        self.db.run(move |p| Ok(p.delete_item(&ns, &key).unwrap_or(Value::Null)))
    }

    pub fn move_batch(&self, source: Vec<String>, dest: Vec<String>) -> DbResult<()> {
        let ns = self.namespace.clone();
        self.db.run(move |p| p.move_batch(&ns, &source, &dest))
    }

    /// Removes keys and gives their values
    pub fn delete_batch(&self, keys: Vec<String>) -> DbResult<Map<String, Value>> {
        let ns = self.namespace.clone();
        self.db.run(move |p| p.delete_batch(&ns, &keys))
    }

    #[cfg(feature = "update-manager")]
    pub fn keys(&self) -> DbResult<Vec<String>> {
        let ns = self.namespace.clone();
        self.db.run(move |p| p.get_namespace_keys(&ns))
    }

    pub fn values(&self) -> DbResult<Vec<Value>> {
        let ns = self.namespace.clone();
        self.db.run(move |p| p.get_namespace_values(&ns))
    }

    pub fn items(&self) -> DbResult<Vec<(String, Value)>> {
        let ns = self.namespace.clone();
        self.db.run(move |p| p.get_namespace_items(&ns))
    }

    pub fn clear(&self) -> DbResult<()> {
        let ns = self.namespace.clone();
        self.db.run(move |p| p.clear_namespace(&ns))
    }

    /// delete_batch, for startup
    pub fn delete_batch_sync(&self, keys: &[String]) -> Result<Map<String, Value>, ServerError> {
        self.db.db.call(|p| p.delete_batch(&self.namespace, keys))
    }

    /// The whole namespace, for startup
    pub fn as_dict(&self) -> Map<String, Value> {
        self.db.get_namespace(&self.namespace, false).unwrap_or_default()
    }
}
