// SPDX-License-Identifier: Apache-2.0
//! The JSON Schemas (draft 2020-12) of the files of an index repository
//! that people write: `index.toml` (`lunar schema index`) and
//! `vendors/<id>.toml` (`lunar schema index-entry`). They state the rules
//! of [`super::format`] that a schema can; the tests keep the two in step.

use serde_json::{Value, json};

use super::format::SCHEMA;

/// A tag name as [`super::format::is_tag`] takes it.
const TAG: &str = r"^(?!.*\.$)(?!.*\.\.)((?!\.)(?![^/]*\.lock(/|$))[A-Za-z0-9._+-]+)(/(?!\.)(?![^/]*\.lock(/|$))[A-Za-z0-9._+-]+)*$";
/// One line with a character that is not whitespace and no control
/// characters.
const LINE: &str = r"^[^\u0000-\u001F\u007F-\u009F]*[^\s\u0000-\u001F\u007F-\u009F][^\u0000-\u001F\u007F-\u009F]*$";

/// The schema of `index.toml`.
pub fn index() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "index.toml",
        "description": "What a LunarKernel index repository allows (schema 1).",
        "type": "object",
        "additionalProperties": false,
        "required": ["schema"],
        "properties": {
            "schema": {
                "description": "Format version of this file.",
                "const": SCHEMA,
            },
            "hosts": {
                "description": "The hosts that entry URLs may name (host or host:port); every host when the key is absent.",
                "type": "array",
                "uniqueItems": true,
                "items": {
                    "type": "string",
                    "pattern": "^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)*(:[0-9]{1,5})?$",
                },
            },
            "reserved": {
                "description": "IDs that only URLs below a prefix may take: an entry whose ID is prefix or starts with <prefix>- must have a URL that starts with url.",
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["prefix", "url"],
                    "properties": {
                        "prefix": {
                            "description": "A vendor ID.",
                            "type": "string",
                            "pattern": "^[a-z0-9][a-z0-9-]*$",
                        },
                        "url": {
                            "description": "An https:// URL that ends with '/'.",
                            "type": "string",
                            "pattern": "^https://[!-~]*/$",
                        },
                    },
                },
            },
        },
    })
}

/// The schema of `vendors/<id>.toml`.
pub fn entry() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "vendors/<id>.toml",
        "description": "One vendor of a LunarKernel index repository and its releases (schema 1).",
        "type": "object",
        "additionalProperties": false,
        "required": ["schema", "id", "url", "owners", "releases"],
        "properties": {
            "schema": {
                "description": "Format version of this file.",
                "const": SCHEMA,
            },
            "id": {
                "description": "The vendor ID: the id of the vendor.toml at the root of each release, and the file name.",
                "type": "string",
                "pattern": "^[a-z0-9][a-z0-9-]*$",
            },
            "url": {
                "description": "The repository: an https:// URL on a host that index.toml allows. It never changes once merged.",
                "type": "string",
                "pattern": "^https://",
            },
            "owners": {
                "description": "Who answers for the entry, for the reviewers of the index.",
                "type": "array",
                "minItems": 1,
                "uniqueItems": true,
                "items": {
                    "type": "string",
                    "maxLength": 200,
                    "pattern": LINE,
                },
            },
            "releases": {
                "description": "The releases, oldest first. Merged releases stay, in their order.",
                "type": "array",
                "minItems": 1,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["tag"],
                    "properties": {
                        "tag": {
                            "description": "A git tag of the URL that points to a commit on its main branch.",
                            "type": "string",
                            "maxLength": 200,
                            "pattern": TAG,
                        },
                        "yanked": {
                            "description": "Why the release should not be used.",
                            "type": "string",
                            "maxLength": 200,
                            "pattern": LINE,
                        },
                    },
                },
            },
        },
    })
}
