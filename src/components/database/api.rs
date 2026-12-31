// The database as the components use it
//
// What returns a DbResult runs on the database's thread. The rest (*_sync and
// the registrations) is for startup and for Python components.

use super::*;

impl MoonrakerDatabase {
    /// Runs statements on the database's thread, after those asked for before.
    /// Awaiting the result waits for them. Dropping it leaves them to be done
    pub fn run<T: Send + 'static>(&self, f: impl FnOnce(&mut SqlProvider) -> Result<T, ServerError> + Send + 'static) -> DbResult<T> {
        self.db.run(f)
    }

    /// Waits until everything asked for so far is done
    pub async fn flush(&self) {
        let _ = self.run(|_| Ok(())).await;
    }

    pub fn insert_item(&self, namespace: &str, key: &Value, value: Value) -> DbResult<()> {
        let (ns, key) = (namespace.to_string(), key.clone());
        self.run(move |p| p.insert_item(&ns, &key, value))
    }

    pub fn delete_item(&self, namespace: &str, key: &Value) -> DbResult<Value> {
        let (ns, key) = (namespace.to_string(), key.clone());
        self.run(move |p| p.delete_item(&ns, &key))
    }

    pub fn get_item(&self, namespace: &str, key: Option<&Value>, default: Option<Value>) -> DbResult<Value> {
        let (ns, key) = (namespace.to_string(), key.cloned());
        self.run(move |p| p.get_item(&ns, key.as_ref(), default))
    }

    /// A statement's rows as JSON objects, see SqlProvider::query
    pub fn sql_query(&self, sql: &str, params: Vec<rusqlite::types::Value>) -> DbResult<Vec<Map<String, Value>>> {
        let sql = sql.to_string();
        self.run(move |p| p.query(&sql, &params))
    }

    /// Executes a statement and gives (rowcount, lastrowid)
    pub fn sql_execute(&self, sql: &str, params: Vec<rusqlite::types::Value>) -> DbResult<(usize, i64)> {
        let sql = sql.to_string();
        self.run(move |p| p.execute(&sql, &params))
    }

    pub fn sql_executemany(&self, sql: &str, params: Vec<Vec<rusqlite::types::Value>>) -> DbResult<usize> {
        let sql = sql.to_string();
        self.run(move |p| p.execute_many(&sql, &params))
    }

    // ***** For startup, on the calling thread *****

    pub fn insert_item_sync(&self, namespace: &str, key: &Value, value: Value) -> Result<(), ServerError> {
        self.db.call(|p| p.insert_item(namespace, key, value))
    }

    pub fn delete_item_sync(&self, namespace: &str, key: &Value) -> Result<Value, ServerError> {
        self.db.call(|p| p.delete_item(namespace, key))
    }

    pub fn get_item_sync(&self, namespace: &str, key: Option<&Value>, default: Option<Value>) -> Result<Value, ServerError> {
        self.db.call(|p| p.get_item(namespace, key, default))
    }

    pub fn get_namespace(&self, namespace: &str, must_exist: bool) -> Result<Map<String, Value>, ServerError> {
        self.db.call(|p| p.get_namespace(namespace, must_exist))
    }

    pub fn sql_execute_sync(&self, sql: &str, params: &[rusqlite::types::Value]) -> Result<(usize, i64), ServerError> {
        self.db.call(|p| p.execute(sql, params))
    }

    pub fn sql_executemany_sync(&self, sql: &str, params: &[Vec<rusqlite::types::Value>]) -> Result<usize, ServerError> {
        self.db.call(|p| p.execute_many(sql, params))
    }

    pub fn register_local_namespace(self: &Rc<Self>, namespace: &str, forbidden: bool, parse_keys: bool) -> Result<NamespaceWrapper, ServerError> {
        if self.registered_namespaces.borrow().contains(namespace) {
            return Err(ServerError::bad(format!("Namespace '{}' already registered", namespace)));
        }
        self.registered_namespaces.borrow_mut().insert(namespace.to_string());
        self.db.call(|p| p.namespaces.insert(namespace.to_string()));
        if forbidden {
            if !self.forbidden_namespaces.borrow().contains(namespace) {
                self.forbidden_namespaces.borrow_mut().insert(namespace.to_string());
                let list: Vec<Value> = self.forbidden_namespaces.borrow().iter().map(|s| json!(s)).collect();
                let _ = self.insert_item_sync("database", &json!("forbidden_namespaces"), Value::Array(list));
            }
        } else if !self.protected_namespaces.borrow().contains(namespace) {
            self.protected_namespaces.borrow_mut().insert(namespace.to_string());
            let list: Vec<Value> = self.protected_namespaces.borrow().iter().map(|s| json!(s)).collect();
            let _ = self.insert_item_sync("database", &json!("protected_namespaces"), Value::Array(list));
        }
        Ok(NamespaceWrapper { namespace: namespace.to_string(), db: self.clone(), parse_keys })
    }

    pub fn wrap_namespace(self: &Rc<Self>, namespace: &str, parse_keys: bool) -> Result<NamespaceWrapper, ServerError> {
        if !self.db.call(|p| p.namespaces.contains(namespace)) {
            return Err(ServerError::new(format!("Namespace '{}' not found", namespace), 404));
        }
        Ok(NamespaceWrapper { namespace: namespace.to_string(), db: self.clone(), parse_keys })
    }

    pub fn unregister_local_namespace(&self, namespace: &str) {
        self.registered_namespaces.borrow_mut().remove(namespace);
        if self.forbidden_namespaces.borrow_mut().remove(namespace) {
            let list: Vec<Value> = self.forbidden_namespaces.borrow().iter().map(|s| json!(s)).collect();
            let _ = self.insert_item_sync("database", &json!("forbidden_namespaces"), Value::Array(list));
        }
        if self.protected_namespaces.borrow_mut().remove(namespace) {
            let list: Vec<Value> = self.protected_namespaces.borrow().iter().map(|s| json!(s)).collect();
            let _ = self.insert_item_sync("database", &json!("protected_namespaces"), Value::Array(list));
        }
    }

    pub fn wipe_local_namespace(&self, namespace: &str) -> Result<(), ServerError> {
        self.db.call(|p| p.clear_namespace(namespace).and_then(|_| p.drop_empty_namespace(namespace)))?;
        self.unregister_local_namespace(namespace);
        Ok(())
    }

    pub fn get_backup_dir(&self) -> PathBuf {
        crate::utils::resolve_path(&PathBuf::from(server().data_path()).join("backup/database"))
    }

    pub fn register_table(&self, table_def: &dyn SqlTableDefinition) -> Result<(), ServerError> {
        let name = table_def.name().to_string();
        if self.registered_tables.borrow().contains(&name) {
            return Err(ServerError::bad(format!("Table '{}' already registered", name)));
        }
        self.registered_tables.borrow_mut().insert(name.clone());
        if self.initialized.get() {
            return Err(ServerError::bad("Table registration must occur during during init."));
        }
        let prototype = cleandoc(&table_def.prototype());
        let (detected_proto, version) = if self.has_table(&name) {
            log::info!("Found registered table {}", name);
            if name == NAMESPACE_TABLE || name == REGISTRATION_TABLE {
                return Err(ServerError::bad(format!("Cannot register table '{}', it is reserved", name)));
            }
            self.lookup_registered_table(&name)
        } else {
            log::info!("Creating table {}...", name);
            self.with_commit(|c| c.execute(&format!("CREATE TABLE {}", prototype), []))?;
            (prototype.clone(), 0)
        };
        if table_def.version() > version {
            table_def.migrate(version, self)?;
            self.save_registered_table(&name, &prototype, table_def.version())?;
        } else if detected_proto != prototype {
            server().add_warning(
                &format!("Table '{}' definition does not match stored definition.  See the log for details.", name),
                None,
                true,
            );
            log::info!("Expected table prototype:\n{}\n\nStored table prototype:\n{}", prototype, detected_proto);
        }
        Ok(())
    }

    pub fn registered_namespaces(&self) -> Vec<String> {
        self.registered_namespaces.borrow().iter().cloned().collect()
    }

    pub fn protected_namespaces(&self) -> Vec<String> {
        self.protected_namespaces.borrow().iter().cloned().collect()
    }

    pub fn forbidden_namespaces(&self) -> Vec<String> {
        self.forbidden_namespaces.borrow().iter().cloned().collect()
    }
}

/// SqliteProvider's calls for Python components, on the calling thread
#[cfg(feature = "plugins")]
impl MoonrakerDatabase {
    pub fn update_item_sync(&self, ns: &str, key: &Value, value: Value) -> Result<(), ServerError> {
        self.db.call(|p| p.update_item(ns, key, value))
    }
    pub fn insert_batch_sync(&self, ns: &str, records: &Map<String, Value>) -> Result<(), ServerError> {
        self.db.call(|p| p.insert_batch(ns, records))
    }
    pub fn sync_namespace_sync(&self, ns: &str, values: &Map<String, Value>) -> Result<(), ServerError> {
        self.db.call(|p| p.sync_namespace(ns, values))
    }
    pub fn move_batch_sync(&self, ns: &str, source: &[String], dest: &[String]) -> Result<(), ServerError> {
        self.db.call(|p| p.move_batch(ns, source, dest))
    }
    pub fn delete_batch_sync(&self, ns: &str, keys: &[String]) -> Result<Map<String, Value>, ServerError> {
        self.db.call(|p| p.delete_batch(ns, keys))
    }
    pub fn get_batch_sync(&self, ns: &str, keys: &[String]) -> Result<Map<String, Value>, ServerError> {
        self.db.call(|p| p.get_batch(ns, keys))
    }
    pub fn clear_namespace(&self, ns: &str) -> Result<(), ServerError> {
        self.db.call(|p| p.clear_namespace(ns))
    }
    pub fn drop_empty_namespace(&self, ns: &str) -> Result<(), ServerError> {
        self.db.call(|p| p.drop_empty_namespace(ns))
    }
    pub fn get_namespace_length(&self, ns: &str) -> Result<i64, ServerError> {
        self.db.call(|p| p.get_namespace_length(ns))
    }
    pub fn get_namespace_keys(&self, ns: &str) -> Result<Vec<String>, ServerError> {
        self.db.call(|p| p.get_namespace_keys(ns))
    }
    pub fn get_namespace_values(&self, ns: &str) -> Result<Vec<Value>, ServerError> {
        self.db.call(|p| p.get_namespace_values(ns))
    }
    pub fn get_namespace_items(&self, ns: &str) -> Result<Vec<(String, Value)>, ServerError> {
        self.db.call(|p| p.get_namespace_items(ns))
    }
    pub fn compact_database(&self) -> Result<Value, ServerError> {
        self.db.call(|p| p.compact_database())
    }
    pub fn backup_database(&self, path: &Path) -> Result<(), ServerError> {
        self.db.call(|p| p.backup_database(path))
    }
    pub fn restore_database(&self, path: &Path) -> Result<Value, ServerError> {
        self.db.call(|p| p.restore_database(path))
    }
    pub fn tables(&self) -> Vec<String> {
        self.db.call(|p| p.tables.iter().cloned().collect())
    }
    pub fn namespaces(&self) -> Vec<String> {
        self.db.call(|p| p.namespaces.iter().cloned().collect())
    }
    /// Its thread runs. Before that calls run in place
    pub fn is_alive(&self) -> bool {
        self.db.is_running()
    }
}
