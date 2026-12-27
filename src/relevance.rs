pub const POLICY: &str = "embeddinggemma300m_chunk6_cosine_clamped_v1";

// A heuristic, not a probability: cosine is the only component that compares between queries.
pub fn from_cosine(cosine: Option<f32>) -> Option<f32> {
    cosine
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finite_cosine_is_bounded_without_invented_calibration() {
        assert_eq!(from_cosine(Some(-0.2)), Some(0.0));
        assert_eq!(from_cosine(Some(0.42)), Some(0.42));
        assert_eq!(from_cosine(Some(1.01)), Some(1.0));
        assert_eq!(from_cosine(None), None);
    }

    #[test]
    fn non_finite_cosine_is_unjudged() {
        assert_eq!(from_cosine(Some(f32::NAN)), None);
        assert_eq!(from_cosine(Some(f32::INFINITY)), None);
        assert_eq!(from_cosine(Some(f32::NEG_INFINITY)), None);
    }

    #[test]
    fn policy_name_tracks_the_pinned_model_and_chunk_identity() {
        let model = crate::config::EMBED_MODEL
            .rsplit('/')
            .next()
            .unwrap()
            .replace('-', "");
        assert_eq!(
            POLICY,
            format!(
                "{model}_chunk{}_cosine_clamped_v1",
                crate::config::CHUNK_VERSION
            )
        );
    }
}
