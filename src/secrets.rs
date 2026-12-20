use crate::annotations::{
    charset, create_checksum, generate, generated_with_checksum, id_iter, length, needs_clone,
    needs_generation, needs_renewal, pattern,
};
use chrono::{DateTime, Utc};
use k8s_openapi::api::core::v1::Secret;
use k8s_openapi::ByteString;
use kube::api::Patch;
use kube::{Api, ResourceExt};
use rand::RngExt;

use crate::errors::{
    CantCreateStringFromRegex, DataUpdateError, DuplicateKeysError, InvalidRegexPattern,
    NoNamespaceForSecret, SecretUpdateError,
};
use std::collections::BTreeMap;

use crate::annotations;
use crate::k8s::K8s;
use std::sync::Arc;
use std::time::SystemTime;
use tracing::log::debug;
use tracing::{error, info};

const FORBIDDEN_CHARS: &[char] = &['+', '?', '*', '{', '}'];

pub fn generate_random_string(
    obj: &Arc<Secret>,
    id: &str,
) -> Result<String, CantCreateStringFromRegex> {
    let length = length(obj, id);
    let charset = charset(obj, id);
    let pattern = pattern(obj, id);
    let random_string = if !charset.is_default() {
        Ok(generate_random_string_from_charset(
            length.get_value(),
            charset.get_value().as_str(),
        ))
    } else {
        match validate_pattern(pattern.get_value().as_str()) {
            Ok(p) => generate_random_string_from_pattern(length.get_value(), p),
            Err(e) => {
                error!("{}", e);
                Err(CantCreateStringFromRegex)
            }
        }
    };
    debug!("Generated random string: {:?}", random_string);
    random_string
}

fn generate_random_string_from_charset(length: usize, charset: &str) -> String {
    let mut rng = rand::rng();
    let charset_b = charset.as_bytes();
    let random_string: String = (0..length)
        .map(|_| {
            let index = rng.random_range(0..charset.len());
            charset_b[index] as char
        })
        .collect();
    random_string
}

fn validate_pattern(pattern: &str) -> Result<&str, InvalidRegexPattern> {
    if pattern.contains(FORBIDDEN_CHARS) {
        return Err(InvalidRegexPattern {
            pattern: pattern.to_string(),
        });
    }
    Ok(pattern)
}

fn generate_random_string_from_pattern(
    length: usize,
    pattern: &str,
) -> Result<String, CantCreateStringFromRegex> {
    let mut rng = rand::rng();
    let pattern_with_length = format!("{:}{{ {:},{:} }}", pattern, length, length);
    debug!("Create random string for pattern {:?}", pattern_with_length);
    let gen = rand_regex::Regex::compile(pattern_with_length.as_str(), length.try_into().unwrap());
    match gen {
        Ok(compiled) => {
            let random_string = (&mut rng)
                .sample_iter(&compiled)
                .next()
                .ok_or(CantCreateStringFromRegex)?;
            Ok(random_string)
        }
        Err(e) => {
            error!("Can't create string from regex: {:?}, {:?}", pattern, e);
            Err(CantCreateStringFromRegex)
        }
    }
}

fn update_annotations(obj: &Arc<Secret>) -> BTreeMap<String, String> {
    let mut secret_annotations = obj.metadata.annotations.clone().unwrap_or_default();
    for id in id_iter(obj) {
        if !generated_with_checksum(obj, &id).exists() {
            // Migration code to make sure that old secret witout the annotations gets the update
            let generated_with_checksum_v1 =
                annotations::V1Annotation::GeneratedWithChecksum.value(&id);
            let checksum = create_checksum(obj, id.as_str());
            secret_annotations.insert(generated_with_checksum_v1, checksum);
        }
        if needs_generation(obj, id.as_str()) {
            debug!(
                "{:?} annotations for id {:?} will be updated",
                obj.name_any(),
                id
            );
            let generated_at_v1 = annotations::V1Annotation::GeneratedAt.value(&id);
            let now: DateTime<Utc> = SystemTime::now().into();
            secret_annotations.insert(generated_at_v1, now.timestamp().to_string());
            let generated_with_checksum_v1 =
                annotations::V1Annotation::GeneratedWithChecksum.value(&id);
            let checksum = create_checksum(obj, id.as_str());
            secret_annotations.insert(generated_with_checksum_v1, checksum);
        }
        if needs_renewal(obj, id.as_str()) {
            secret_annotations.insert(
                annotations::V1Annotation::Renewal.value(&id),
                "false".to_string(),
            );
        }
        let checksum = create_checksum(obj, id.as_str());
        debug!("Adding checksum {:?} for config with ID {:?}", checksum, id);
        let checksum_v1: String = annotations::V1Annotation::ConfigChecksum.value(&id);
        secret_annotations.insert(checksum_v1, checksum);
    }
    secret_annotations
}

/// Collect all field names that will be generated/updated and check for duplicates
fn validate_no_duplicate_keys(obj: &Arc<Secret>) -> Result<(), DuplicateKeysError> {
    use std::collections::HashSet;
    let mut field_names = HashSet::new();
    let mut duplicates = Vec::new();

    for id in id_iter(obj) {
        let field_name = generate(obj, &id).get_value();

        // Check if this field name is already registered
        if !field_names.insert(field_name.clone()) {
            duplicates.push(field_name);
        }
    }

    if duplicates.is_empty() {
        Ok(())
    } else {
        Err(DuplicateKeysError { duplicates })
    }
}

fn update_data(obj: &Arc<Secret>) -> Result<BTreeMap<String, ByteString>, DataUpdateError> {
    // Validate no duplicate keys before processing
    if let Err(e) = validate_no_duplicate_keys(obj) {
        error!("{}", e);
        return Err(DataUpdateError);
    }

    let mut data = obj.data.clone().unwrap_or_default();
    for id in id_iter(obj) {
        if needs_generation(obj, id.as_str()) {
            debug!(
                "{:?} data for id {:?} will be generated",
                obj.name_any(),
                id
            );
            update_data_field(&mut data, obj, &id)?;
        }
        if needs_renewal(obj, id.as_str()) {
            debug!("{:?} for id {:?} needs to be renewed", obj.name_any(), id);
            update_data_field(&mut data, obj, &id)?;
        }
        if needs_clone(obj, id.as_str()) {
            debug!("{:?} for id {:?} needs to get cloned", obj.name_any(), id);
            clone_data_field(&mut data, obj, &id)?;
        }
    }
    Ok(data)
}

fn update_data_field(
    secret_data: &mut BTreeMap<String, ByteString>,
    obj: &Arc<Secret>,
    id: &str,
) -> Result<(), DataUpdateError> {
    let key = annotations::generate(obj, id);
    match generate_random_string(obj, id) {
        Ok(value) => {
            secret_data.insert(key.get_value(), ByteString(value.into_bytes()));
            Ok(())
        }
        Err(e) => {
            error!(
                "Can't generate random string for {:?}: {:?}",
                obj.name_any(),
                e
            );
            Err(DataUpdateError)
        }
    }
}

fn clone_data_field(
    secret_data: &mut BTreeMap<String, ByteString>,
    obj: &Arc<Secret>,
    id: &str,
) -> Result<(), DataUpdateError> {
    let target_field = annotations::generate(obj, id);
    let clone_from_id = annotations::clone_from(obj, id).get_value();
    let source_field = generate(obj, &clone_from_id);
    if !source_field.exists() {
        error!(
            "Can't clone field! No annotation for field with id {:?}",
            clone_from_id
        );
        return Err(DataUpdateError);
    }
    if annotations::clone_from(obj, &clone_from_id).exists() {
        error!(
            "It's not allowed to clone an already cloned field: {:?}",
            clone_from_id
        );
        return Err(DataUpdateError);
    }
    let source_value = secret_data
        .get(&source_field.get_value())
        .cloned()
        .ok_or_else(|| {
            error!(
                "Can't clone field! Data field for annotation with with id {:?} is empty",
                clone_from_id
            );
            DataUpdateError
        })?;
    secret_data.insert(target_field.get_value(), source_value);
    Ok(())
}

fn get_updated_secret(obj: &Arc<Secret>) -> Result<Secret, SecretUpdateError> {
    let data = update_data(obj).map_err(|_| SecretUpdateError)?;
    let annotations = update_annotations(obj);
    Ok(Secret {
        data: Some(data),
        metadata: kube::api::ObjectMeta {
            annotations: Some(annotations),
            ..Default::default()
        },
        ..Default::default()
    })
}

pub async fn update(obj: &Arc<Secret>, k8s: &K8s) -> Result<Secret, SecretUpdateError> {
    let namespace = match obj.namespace() {
        Some(ns) => ns,
        None => {
            error!("{:?}", NoNamespaceForSecret);
            return Err(SecretUpdateError);
        }
    };
    let secrets: Api<Secret> = Api::namespaced(K8s::get_client().await, &namespace);
    let updated_secret = get_updated_secret(obj)?;
    if k8s.dry_run {
        info!(
            "[DRY-RUN] Would generate and apply secret {:?} in namespace {:?}",
            obj.name_any(),
            namespace
        );
    }
    match secrets
        .patch(
            &obj.name_any(),
            &k8s.get_patch_params(),
            &Patch::Apply(&updated_secret),
        )
        .await
    {
        Ok(_) => {
            if !k8s.dry_run {
                info!("Secret {:?} updated successfully!", obj.name_any());
            }
            Ok(updated_secret)
        }
        Err(e) => {
            error!("Failed to patch secret {:?}: {:?}", obj.name_any(), e);
            Err(SecretUpdateError)
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::annotations::create_checksum;
    use crate::secrets::{generate_random_string, update_annotations, update_data};
    use chrono::{DateTime, Utc};
    use k8s_openapi::api::core::v1::Secret;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

    use k8s_openapi::ByteString;
    use regex::Regex;
    use rstest::rstest;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::SystemTime;

    use super::clone_data_field;

    fn build_secret_with_annotations(annotations: Vec<(String, String)>) -> Secret {
        let annotation_map = annotations
            .into_iter()
            .collect::<BTreeMap<String, String>>();
        Secret {
            metadata: ObjectMeta {
                annotations: Some(annotation_map),
                ..ObjectMeta::default()
            },
            ..Secret::default()
        }
    }

    #[rstest]
    #[case("v1.secret.runo.rocks/length-0", "1", 1)]
    #[case("v1.secret.runo.rocks/length-0", "10", 10)]
    fn test_generate_random_string_length(
        #[case] key: String,
        #[case] value: String,
        #[case] count: usize,
    ) {
        let secret = build_secret_with_annotations(vec![(key, value)]);
        let result = generate_random_string(&Arc::from(secret), "0").unwrap();
        debug_assert_eq!(result.chars().count(), count);
    }

    #[rstest]
    #[case("v1.secret.runo.rocks/charset-0", "abcd")]
    fn test_generate_random_string_charset_match(#[case] key: String, #[case] value: String) {
        let secret = build_secret_with_annotations(vec![(key, value)]);
        let result = generate_random_string(&Arc::from(secret), "0").unwrap();
        let re = Regex::new(r"[abcd]+").unwrap();
        assert!(re.is_match(result.as_str()));
    }

    #[rstest]
    #[case("v1.secret.runo.rocks/charset-0", "abcd")]
    fn test_generate_random_string_charset_no_match(#[case] key: String, #[case] value: String) {
        let secret = build_secret_with_annotations(vec![(key, value)]);
        let result = generate_random_string(&Arc::from(secret), "0").unwrap();
        let re = Regex::new(r"[e-zA-Z]+").unwrap();
        assert!(!re.is_match(result.as_str()));
    }

    #[rstest]
    #[case("v1.secret.runo.rocks/pattern-0", "\\S")]
    fn test_generate_random_string_pattern_match(#[case] key: String, #[case] value: String) {
        let secret = build_secret_with_annotations(vec![(key, value)]);
        let result = generate_random_string(&Arc::from(secret), "0").unwrap();
        let re = Regex::new(r"[\S]+").unwrap();
        assert!(re.is_match(result.as_str()));
    }

    #[rstest]
    #[case("v1.secret.runo.rocks/pattern-0", "\\S")]
    fn test_generate_random_string_pattern_no_match(#[case] key: String, #[case] value: String) {
        let secret = build_secret_with_annotations(vec![(key, value)]);
        let result = generate_random_string(&Arc::from(secret), "0").unwrap();
        let re = Regex::new(r"[\s]+").unwrap();
        assert!(!re.is_match(result.as_str()));
    }

    #[rstest]
    #[case("v1.secret.runo.rocks/pattern-0", "")]
    fn test_generate_random_string_pattern_error(#[case] key: String, #[case] value: String) {
        let secret = build_secret_with_annotations(vec![(key, value)]);
        let result = generate_random_string(&Arc::from(secret), "0");
        assert!(result.is_err())
    }

    #[rstest]
    #[case("v1.secret.runo.rocks/pattern-0", "[abcd]+")]
    #[case("v1.secret.runo.rocks/pattern-0", "[abcd]?")]
    #[case("v1.secret.runo.rocks/pattern-0", "[abcd]*")]
    #[case("v1.secret.runo.rocks/pattern-0", "[abcd]{1, 10}")]
    fn test_generate_random_string_pattern_invalid(#[case] key: String, #[case] value: String) {
        let secret = build_secret_with_annotations(vec![(key, value)]);
        let result = generate_random_string(&Arc::from(secret), "0");
        assert!(result.is_err())
    }

    #[rstest]
    #[case(vec![("v1.secret.runo.rocks/generate-0".to_string(), "username".to_string()),
    ("v1.secret.runo.rocks/pattern-0".to_string(), "\\S".to_string())])]
    fn test_update_annotations(#[case] annotations: Vec<(String, String)>) {
        let secret = build_secret_with_annotations(annotations);
        let start: DateTime<Utc> = SystemTime::now().into();
        let annotations = update_annotations(&Arc::from(secret));
        let end: DateTime<Utc> = SystemTime::now().into();
        assert!(annotations.contains_key("v1.secret.runo.rocks/generated-at-0"));
        assert!(annotations.contains_key("v1.secret.runo.rocks/config-checksum-0"));
        let timestamp: i64 = annotations
            .get("v1.secret.runo.rocks/generated-at-0")
            .unwrap()
            .parse()
            .unwrap();
        let later_or_equal_start = timestamp >= start.timestamp();
        let before_or_equal_end = timestamp <= end.timestamp();
        assert!(later_or_equal_start);
        assert!(before_or_equal_end);
    }

    #[rstest]
    #[case(vec![("v1.secret.runo.rocks/generate-0".to_string(), "username".to_string()),
    ("v1.secret.runo.rocks/renewal-0".to_string(), "true".to_string())])]
    fn test_update_annotations_needs_renewal(#[case] annotations: Vec<(String, String)>) {
        let secret = build_secret_with_annotations(annotations);
        let annotations = update_annotations(&Arc::from(secret));
        assert!(annotations.contains_key("v1.secret.runo.rocks/renewal-0"));
        let needs_renewal: bool = annotations
            .get("v1.secret.runo.rocks/renewal-0")
            .unwrap()
            .parse()
            .unwrap();
        assert!(!needs_renewal);
    }

    #[rstest]
    #[case("v1.secret.runo.rocks/renewal-0", "false")]
    fn test_update_annotations_no_need_for_renewal(#[case] key: String, #[case] value: String) {
        let secret = build_secret_with_annotations(vec![(key, value)]);
        let annotations = update_annotations(&Arc::from(secret));
        assert!(annotations.contains_key("v1.secret.runo.rocks/renewal-0"));
        let needs_renewal: bool = annotations
            .get("v1.secret.runo.rocks/renewal-0")
            .unwrap()
            .parse()
            .unwrap();
        assert!(!needs_renewal);
    }

    #[rstest]
    #[case("v1.secret.runo.rocks/generate-0", "username")]
    fn test_update_data(#[case] key: String, #[case] value: String) {
        let secret = build_secret_with_annotations(vec![(key, value)]);
        let data = update_data(&Arc::from(secret)).unwrap();
        assert!(data.contains_key("username"));
    }

    #[rstest]
    #[case("v1.secret.runo.rocks/generate-0", "username")]
    fn test_update_annotations_creates_config_checksum(#[case] key: String, #[case] value: String) {
        let secret = build_secret_with_annotations(vec![(key, value)]);
        let annotations = update_annotations(&Arc::from(secret.clone()));
        assert!(annotations.contains_key("v1.secret.runo.rocks/config-checksum-0"));
        let checksum = annotations
            .get("v1.secret.runo.rocks/config-checksum-0")
            .unwrap();
        assert_eq!(*checksum, create_checksum(&Arc::from(secret), "0"));
    }

    #[rstest]
    #[case(vec![("v1.secret.runo.rocks/generate-0".to_string(), "username".to_string()),
    ("v1.secret.runo.rocks/generate-1".to_string(), "username-cloned".to_string()),
    ("v1.secret.runo.rocks/clone-from-1".to_string(), "0".to_string())])]
    fn test_clone_data_field(#[case] annotations: Vec<(String, String)>) {
        let secret = Arc::new(build_secret_with_annotations(annotations));
        let mut data = BTreeMap::from([(
            "username".to_string(),
            ByteString("clone-me".as_bytes().to_vec()),
        )]);
        clone_data_field(&mut data, &secret, "1").unwrap();
        assert_eq!(
            data.get("username-cloned").unwrap().0,
            "clone-me".as_bytes().to_vec()
        );
    }

    #[rstest]
    #[case(vec![("v1.secret.runo.rocks/generate-0".to_string(), "username".to_string()),
    ("v1.secret.runo.rocks/generate-1".to_string(), "username-cloned-1".to_string()),
    ("v1.secret.runo.rocks/clone-from-1".to_string(), "0".to_string()),
    ("v1.secret.runo.rocks/generate-2".to_string(), "username-cloned-2".to_string()),
    ("v1.secret.runo.rocks/clone-from-2".to_string(), "0".to_string())])]
    fn test_clone_multiple_data_fields(#[case] annotations: Vec<(String, String)>) {
        let secret = Arc::new(build_secret_with_annotations(annotations));
        let mut data = BTreeMap::from([(
            "username".to_string(),
            ByteString("clone-me".as_bytes().to_vec()),
        )]);
        clone_data_field(&mut data, &secret, "1").unwrap();
        clone_data_field(&mut data, &secret, "2").unwrap();
        assert_eq!(
            data.get("username-cloned-1").unwrap().0,
            "clone-me".as_bytes().to_vec()
        );
        assert_eq!(
            data.get("username-cloned-2").unwrap().0,
            "clone-me".as_bytes().to_vec()
        );
    }

    #[rstest]
    #[case(vec![("v1.secret.runo.rocks/generate-0".to_string(), "username".to_string()),
    ("v1.secret.runo.rocks/generate-1".to_string(), "username-cloned-1".to_string()),
    ("v1.secret.runo.rocks/clone-from-1".to_string(), "0".to_string()),
    ("v1.secret.runo.rocks/generate-2".to_string(), "username-cloned-2".to_string()),
    ("v1.secret.runo.rocks/clone-from-2".to_string(), "1".to_string())])]
    fn test_dont_clone_chained_data_fields(#[case] annotations: Vec<(String, String)>) {
        let secret = Arc::new(build_secret_with_annotations(annotations));
        let mut data = BTreeMap::from([(
            "username".to_string(),
            ByteString("clone-me".as_bytes().to_vec()),
        )]);
        clone_data_field(&mut data, &secret, "1").unwrap();
        assert_eq!(
            data.get("username-cloned-1").unwrap().0,
            "clone-me".as_bytes().to_vec()
        );
        assert!(clone_data_field(&mut data, &secret, "2").is_err());
    }

    #[rstest]
    #[case(vec![
        ("v1.secret.runo.rocks/generate-0".to_string(), "username".to_string()),
        ("v1.secret.runo.rocks/generate-1".to_string(), "username".to_string())
    ])]
    fn test_update_data_fails_on_duplicate_keys(#[case] annotations: Vec<(String, String)>) {
        let secret = build_secret_with_annotations(annotations);
        let result = update_data(&Arc::from(secret));
        // Should fail because both generate-0 and generate-1 produce "username"
        assert!(result.is_err());
    }

    #[rstest]
    #[case(vec![
        ("v1.secret.runo.rocks/generate-0".to_string(), "username".to_string()),
        ("v1.secret.runo.rocks/generate-1".to_string(), "password".to_string())
    ])]
    fn test_update_data_succeeds_with_unique_keys(#[case] annotations: Vec<(String, String)>) {
        let secret = build_secret_with_annotations(annotations);
        let result = update_data(&Arc::from(secret));
        assert!(result.is_ok());
        let data = result.unwrap();
        assert!(data.contains_key("username"));
        assert!(data.contains_key("password"));
    }

    #[rstest]
    #[case(vec![
        ("v1.secret.runo.rocks/generate-0".to_string(), "username".to_string()),
        ("v1.secret.runo.rocks/generate-1".to_string(), "username".to_string()),
        ("v1.secret.runo.rocks/generate-2".to_string(), "password".to_string())
    ])]
    fn test_update_data_fails_with_multiple_duplicates(#[case] annotations: Vec<(String, String)>) {
        let secret = build_secret_with_annotations(annotations);
        let result = update_data(&Arc::from(secret));
        // Should fail because generate-0 and generate-1 both produce "username"
        assert!(result.is_err());
    }

    #[rstest]
    #[case(vec![
        ("v1.secret.runo.rocks/generate-0".to_string(), "username".to_string()),
        ("v1.secret.runo.rocks/generate-1".to_string(), "username".to_string()),
        ("v1.secret.runo.rocks/clone-from-1".to_string(), "0".to_string())
    ])]
    fn test_update_data_fails_with_duplicate_generate_and_clone(
        #[case] annotations: Vec<(String, String)>,
    ) {
        let secret = build_secret_with_annotations(annotations);
        let result = update_data(&Arc::from(secret));
        // generate-0 produces "username", generate-1 produces "username" - duplicate!
        assert!(result.is_err());
    }

    #[rstest]
    #[case(vec![
        ("v1.secret.runo.rocks/generate-0".to_string(), "username".to_string()),
        ("v1.secret.runo.rocks/generate-1".to_string(), "password".to_string()),
        ("v1.secret.runo.rocks/clone-from-1".to_string(), "0".to_string()),
        ("v1.secret.runo.rocks/generate-2".to_string(), "username".to_string())
    ])]
    fn test_update_data_fails_with_clone_and_generate_duplicate(
        #[case] annotations: Vec<(String, String)>,
    ) {
        let secret = build_secret_with_annotations(annotations);
        let result = update_data(&Arc::from(secret));
        // generate-0 produces "username", generate-2 produces "username" - duplicate!
        assert!(result.is_err());
    }

    #[rstest]
    #[case(vec![
        ("v1.secret.runo.rocks/generate-0".to_string(), "username".to_string()),
        ("v1.secret.runo.rocks/generate-1".to_string(), "username-cloned".to_string()),
        ("v1.secret.runo.rocks/clone-from-1".to_string(), "0".to_string())
    ])]
    fn test_update_data_succeeds_with_clone_unique_keys(
        #[case] annotations: Vec<(String, String)>,
    ) {
        let secret = build_secret_with_annotations(annotations);
        let result = update_data(&Arc::from(secret));
        // This should succeed - generate-0 produces "username", generate-1 produces "username-cloned", clone copies username to username-cloned
        assert!(result.is_ok());
        let data = result.unwrap();
        assert!(data.contains_key("username"));
        assert!(data.contains_key("username-cloned"));
    }
}
