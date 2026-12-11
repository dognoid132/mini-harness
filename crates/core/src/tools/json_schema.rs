use std::collections::{BTreeMap, BTreeSet};

/// The JSON Schema shapes used by built-in tools.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum JsonSchema {
    String,
    Object {
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        properties: BTreeMap<String, JsonSchema>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        required: Vec<String>,
    },
}

impl JsonSchema {
    pub fn object<'a>(
        properties: impl IntoIterator<Item = (&'a str, Self)>,
        required: &[&str],
    ) -> Self {
        Self::Object {
            properties: properties
                .into_iter()
                .map(|(name, schema)| (name.to_owned(), schema))
                .collect(),
            required: required.iter().map(|name| (*name).to_owned()).collect(),
        }
    }

    pub(super) fn validate_parameters(&self) -> Result<(), &'static str> {
        if !matches!(self, Self::Object { .. }) {
            return Err("tool parameters must be an object");
        }
        self.validate()
    }

    fn validate(&self) -> Result<(), &'static str> {
        if let Self::Object {
            properties,
            required,
        } = self
        {
            let mut seen = BTreeSet::new();
            for name in required {
                if !properties.contains_key(name) {
                    return Err("required fields must be declared in properties");
                }
                if !seen.insert(name) {
                    return Err("required fields must be unique");
                }
            }
            for schema in properties.values() {
                schema.validate()?;
            }
        }
        Ok(())
    }
}
