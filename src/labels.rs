use k8s_openapi::api::core::v1::Secret;

pub const MANAGED_LABEL: &str = "v1.secret.runo.rocks/managed";

pub fn managed_by_us(obj: &Secret) -> bool {
    obj.metadata
        .labels
        .as_ref()
        .and_then(|l| l.get(MANAGED_LABEL))
        .is_some_and(|val| val == "true")
}

#[cfg(test)]
mod tests {
    use super::{managed_by_us, MANAGED_LABEL};
    use k8s_openapi::api::core::v1::Secret;
    use rstest::rstest;
    use std::collections::BTreeMap;

    #[rstest]
    #[case(None, false)]
    #[case(Some("false"), false)]
    #[case(Some("true"), true)]
    fn managed_label(#[case] value: Option<&str>, #[case] expected: bool) {
        let labels =
            value.map(|value| BTreeMap::from([(MANAGED_LABEL.to_string(), value.to_string())]));
        let secret = Secret {
            metadata: kube::api::ObjectMeta {
                labels,
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(managed_by_us(&secret), expected);
    }
}
