//! In-memory secret backend for tests.
//!
//! One backend can serve both the Zoom token store and the destination secret
//! resolver, which lets credential-isolation tests prove that writes to one
//! keychain reference never change another reference.

use std::collections::BTreeMap;
use std::sync::Mutex;

use zoom_exporter_core::error::{ExporterError, Result};

use crate::keychain::SecretBackend;
use crate::provider::SecretResolver;

pub(crate) struct MemorySecretBackend {
    values: Mutex<BTreeMap<String, String>>,
    reads: Mutex<Vec<String>>,
    writes: Mutex<Vec<String>>,
}

impl MemorySecretBackend {
    pub(crate) fn new() -> Self {
        Self {
            values: Mutex::new(BTreeMap::new()),
            reads: Mutex::new(Vec::new()),
            writes: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn put(&self, reference: &str, value: &str) {
        self.values
            .lock()
            .expect("memory secret values poisoned")
            .insert(reference.to_owned(), value.to_owned());
    }

    pub(crate) fn get(&self, reference: &str) -> Option<String> {
        self.values
            .lock()
            .expect("memory secret values poisoned")
            .get(reference)
            .cloned()
    }

    pub(crate) fn reads(&self) -> Vec<String> {
        self.reads
            .lock()
            .expect("memory secret reads poisoned")
            .clone()
    }

    pub(crate) fn writes(&self) -> Vec<String> {
        self.writes
            .lock()
            .expect("memory secret writes poisoned")
            .clone()
    }
}

impl SecretBackend for MemorySecretBackend {
    fn load(&self, reference: &str) -> Result<Option<String>> {
        self.reads
            .lock()
            .expect("memory secret reads poisoned")
            .push(reference.to_owned());
        Ok(self.get(reference))
    }

    fn store(&self, reference: &str, value: &str) -> Result<()> {
        self.writes
            .lock()
            .expect("memory secret writes poisoned")
            .push(reference.to_owned());
        self.put(reference, value);
        Ok(())
    }

    fn delete(&self, reference: &str) -> Result<()> {
        self.values
            .lock()
            .expect("memory secret values poisoned")
            .remove(reference);
        Ok(())
    }
}

impl SecretResolver for MemorySecretBackend {
    fn resolve(&self, reference: &str) -> Result<String> {
        self.load(reference)?.ok_or_else(|| {
            ExporterError::Keychain(format!(
                "secret reference '{reference}' is not present in the in-memory backend"
            ))
        })
    }
}
