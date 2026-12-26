//! Bounded, non-backtracking prim path selector grammar for generic USD selective adoption.

use openusd::sdf::Path as SdfPath;
use thiserror::Error;

/// Maximum number of selectors permitted in a single selective adoption request.
const MAX_SELECTORS: usize = 32;

/// Maximum UTF-8 byte length permitted for a selector `subtree_root` or `prim_pattern`.
const MAX_PATTERN_BYTES: usize = 512;

/// Maximum number of path segments permitted in a selector path or pattern.
const MAX_PATH_SEGMENTS: usize = 32;

/// Maximum total wildcard characters (`*` and `?`) permitted in one `prim_pattern`.
pub(super) const MAX_WILDCARDS_PER_PATTERN: usize = 8;

/// Maximum number of `**` recursive wildcard segments permitted in one `prim_pattern`.
const MAX_DOUBLE_STAR_PER_PATTERN: usize = 1;

/// Maximum UTF-8 byte length permitted for an optional `prim_type_filter`.
const MAX_TYPE_FILTER_BYTES: usize = 64;

/// User-supplied selector targeting existing authored prims under a bounded subtree.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct AdoptionSelectorInput {
    pub subtree_root: String,
    pub prim_pattern: String,
    pub prim_type_filter: Option<String>,
}

/// Validation failure returned when a selective adoption selector violates grammar bounds.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
#[error("selector[{selector_index}]: {reason}")]
pub(super) struct SelectorValidationError {
    pub(super) selector_index: usize,
    pub(super) reason: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum PatternSegment {
    DoubleStar,
    Glob(String),
}

/// Validated, pre-compiled adoption selector that evaluates prim paths in bounded O(S * P) time.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CompiledAdoptionSelector {
    subtree_segments: Vec<String>,
    pattern_segments: Vec<PatternSegment>,
    prim_type_filter: Option<String>,
}

impl CompiledAdoptionSelector {
    /// Validates and compiles a single user-supplied selector against all safety bounds.
    pub(super) fn compile(
        selector_index: usize,
        input: &AdoptionSelectorInput,
    ) -> Result<Self, SelectorValidationError> {
        let subtree_segments = validate_subtree_root(selector_index, &input.subtree_root)?;
        let pattern_segments =
            validate_prim_pattern(selector_index, &input.prim_pattern, &subtree_segments)?;
        let prim_type_filter =
            validate_type_filter(selector_index, input.prim_type_filter.as_deref())?;

        Ok(Self {
            subtree_segments,
            pattern_segments,
            prim_type_filter,
        })
    }

    /// Returns `true` if `prim_path` (and optional USD `prim_type_name`) matches this selector.
    #[must_use]
    pub(super) fn matches(&self, prim_path: &str, prim_type_name: Option<&str>) -> bool {
        if prim_path == "/" || !prim_path.starts_with('/') {
            return false;
        }
        if prim_path
            .bytes()
            .any(|byte| matches!(byte, b'{' | b'}' | b'.'))
        {
            return false;
        }
        if let Some(expected_type) = self.prim_type_filter.as_deref()
            && prim_type_name != Some(expected_type)
        {
            return false;
        }

        let path_segments: Vec<&str> = prim_path[1..].split('/').collect();
        if path_segments.is_empty() || path_segments.iter().any(|segment| segment.is_empty()) {
            return false;
        }
        if !self.subtree_segments.is_empty() {
            if path_segments.len() < self.subtree_segments.len() {
                return false;
            }
            for (expected, actual) in self.subtree_segments.iter().zip(&path_segments) {
                if expected.as_str() != *actual {
                    return false;
                }
            }
        }

        match_segments_dp(&self.pattern_segments, &path_segments)
    }
}

/// Validates and compiles a bounded list of selective adoption selectors.
pub(super) fn compile_selectors(
    inputs: &[AdoptionSelectorInput],
) -> Result<Vec<CompiledAdoptionSelector>, Vec<SelectorValidationError>> {
    if inputs.is_empty() {
        return Err(vec![SelectorValidationError {
            selector_index: 0,
            reason: "at least one adoption selector is required".to_owned(),
        }]);
    }
    if inputs.len() > MAX_SELECTORS {
        return Err(vec![SelectorValidationError {
            selector_index: MAX_SELECTORS,
            reason: format!(
                "selector count {} exceeds maximum of {MAX_SELECTORS}",
                inputs.len()
            ),
        }]);
    }

    let mut compiled = Vec::with_capacity(inputs.len());
    let mut errors = Vec::new();
    for (index, input) in inputs.iter().enumerate() {
        match CompiledAdoptionSelector::compile(index, input) {
            Ok(selector) => compiled.push(selector),
            Err(err) => errors.push(err),
        }
    }
    if errors.is_empty() {
        Ok(compiled)
    } else {
        Err(errors)
    }
}

fn validate_subtree_root(
    selector_index: usize,
    subtree_root: &str,
) -> Result<Vec<String>, SelectorValidationError> {
    let fail = |reason: String| SelectorValidationError {
        selector_index,
        reason,
    };
    if subtree_root.is_empty() {
        return Err(fail("subtree_root must not be empty".to_owned()));
    }
    if subtree_root.len() > MAX_PATTERN_BYTES {
        return Err(fail(format!(
            "subtree_root length {} exceeds maximum of {MAX_PATTERN_BYTES} bytes",
            subtree_root.len()
        )));
    }
    if subtree_root
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(fail(
            "subtree_root must not contain whitespace or control characters".to_owned(),
        ));
    }
    if subtree_root == "/" {
        return Ok(Vec::new());
    }
    if !subtree_root.starts_with('/') {
        return Err(fail(
            "subtree_root must be an absolute prim path".to_owned(),
        ));
    }
    if subtree_root.ends_with('/') || subtree_root.contains("//") {
        return Err(fail(
            "subtree_root must not contain trailing or empty path segments".to_owned(),
        ));
    }
    if subtree_root
        .bytes()
        .any(|byte| matches!(byte, b'{' | b'}' | b'.' | b'*' | b'?' | b'\\'))
    {
        return Err(fail(
            "subtree_root must be a literal absolute prim path without wildcards, dots, or variant selections"
                .to_owned(),
        ));
    }

    let parsed = SdfPath::new(subtree_root)
        .map_err(|err| fail(format!("subtree_root is not a valid USD prim path: {err}")))?;
    if !parsed.is_abs() || parsed.is_property() || parsed.has_variant_selection() {
        return Err(fail(
            "subtree_root must be an absolute non-property prim path without variant selections"
                .to_owned(),
        ));
    }

    let segments: Vec<String> = subtree_root[1..].split('/').map(str::to_owned).collect();
    if segments.len() > MAX_PATH_SEGMENTS {
        return Err(fail(format!(
            "subtree_root has {} segments, exceeding maximum of {MAX_PATH_SEGMENTS}",
            segments.len()
        )));
    }
    Ok(segments)
}

fn validate_prim_pattern(
    selector_index: usize,
    prim_pattern: &str,
    subtree_segments: &[String],
) -> Result<Vec<PatternSegment>, SelectorValidationError> {
    let fail = |reason: String| SelectorValidationError {
        selector_index,
        reason,
    };
    if prim_pattern.is_empty() {
        return Err(fail("prim_pattern must not be empty".to_owned()));
    }
    if prim_pattern.len() > MAX_PATTERN_BYTES {
        return Err(fail(format!(
            "prim_pattern length {} exceeds maximum of {MAX_PATTERN_BYTES} bytes",
            prim_pattern.len()
        )));
    }
    if prim_pattern
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(fail(
            "prim_pattern must not contain whitespace or control characters".to_owned(),
        ));
    }
    if !prim_pattern.starts_with('/') {
        return Err(fail("prim_pattern must start with '/'".to_owned()));
    }
    if prim_pattern == "/" {
        return Err(fail(
            "prim_pattern must target prims below the pseudo-root '/'".to_owned(),
        ));
    }
    if prim_pattern.ends_with('/') || prim_pattern.contains("//") {
        return Err(fail(
            "prim_pattern must not contain trailing or empty path segments".to_owned(),
        ));
    }

    let raw_segments: Vec<&str> = prim_pattern[1..].split('/').collect();
    if raw_segments.len() > MAX_PATH_SEGMENTS {
        return Err(fail(format!(
            "prim_pattern has {} segments, exceeding maximum of {MAX_PATH_SEGMENTS}",
            raw_segments.len()
        )));
    }

    let mut double_star_count: usize = 0;
    let mut wildcard_count: usize = 0;
    let mut pattern_segments: Vec<PatternSegment> = Vec::with_capacity(raw_segments.len());

    for segment in raw_segments {
        if segment.is_empty() {
            return Err(fail("prim_pattern contains an empty segment".to_owned()));
        }
        if segment == "**" {
            double_star_count += 1;
            if double_star_count > MAX_DOUBLE_STAR_PER_PATTERN {
                return Err(fail(format!(
                    "prim_pattern exceeds maximum of {MAX_DOUBLE_STAR_PER_PATTERN} '**' segment"
                )));
            }
            wildcard_count += 2;
            if wildcard_count > MAX_WILDCARDS_PER_PATTERN {
                return Err(fail(format!(
                    "prim_pattern exceeds maximum of {MAX_WILDCARDS_PER_PATTERN} wildcard characters"
                )));
            }
            pattern_segments.push(PatternSegment::DoubleStar);
            continue;
        }
        if segment.contains("**") {
            return Err(fail(
                "prim_pattern may use '**' only as an entire path segment".to_owned(),
            ));
        }
        for byte in segment.bytes() {
            if !(byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'*' | b'?')) {
                return Err(fail(format!(
                    "prim_pattern segment '{segment}' contains disallowed character '{}'",
                    byte as char
                )));
            }
            if matches!(byte, b'*' | b'?') {
                wildcard_count += 1;
                if wildcard_count > MAX_WILDCARDS_PER_PATTERN {
                    return Err(fail(format!(
                        "prim_pattern exceeds maximum of {MAX_WILDCARDS_PER_PATTERN} wildcard characters"
                    )));
                }
            }
        }
        pattern_segments.push(PatternSegment::Glob(segment.to_owned()));
    }

    if !subtree_segments.is_empty() {
        if pattern_segments.len() < subtree_segments.len() {
            return Err(fail(
                "prim_pattern must be scoped within subtree_root".to_owned(),
            ));
        }
        for (expected, actual) in subtree_segments.iter().zip(&pattern_segments) {
            let matches_literal =
                matches!(actual, PatternSegment::Glob(segment) if segment == expected);
            if !matches_literal {
                return Err(fail(
                    "prim_pattern must begin with the literal subtree_root prefix".to_owned(),
                ));
            }
        }
    }

    Ok(pattern_segments)
}

fn validate_type_filter(
    selector_index: usize,
    filter: Option<&str>,
) -> Result<Option<String>, SelectorValidationError> {
    let Some(raw) = filter else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Err(SelectorValidationError {
            selector_index,
            reason: "prim_type_filter must not be empty when provided".to_owned(),
        });
    }
    if raw.len() > MAX_TYPE_FILTER_BYTES {
        return Err(SelectorValidationError {
            selector_index,
            reason: format!(
                "prim_type_filter length {} exceeds maximum of {MAX_TYPE_FILTER_BYTES} bytes",
                raw.len()
            ),
        });
    }
    if !raw
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(SelectorValidationError {
            selector_index,
            reason: format!("prim_type_filter '{raw}' contains non-identifier characters"),
        });
    }
    Ok(Some(raw.to_owned()))
}

fn match_segments_dp(pattern: &[PatternSegment], path: &[&str]) -> bool {
    let path_len = path.len();
    let mut dp = vec![false; path_len + 1];
    dp[0] = true;

    for pat in pattern {
        let mut next = vec![false; path_len + 1];
        match pat {
            PatternSegment::DoubleStar => {
                let mut seen = false;
                for idx in 0..=path_len {
                    if dp[idx] {
                        seen = true;
                    }
                    next[idx] = seen;
                }
            }
            PatternSegment::Glob(glob) => {
                for idx in 0..path_len {
                    if dp[idx] && glob_match_segment(glob, path[idx]) {
                        next[idx + 1] = true;
                    }
                }
            }
        }
        dp = next;
    }

    dp[path_len]
}

fn glob_match_segment(pattern: &str, text: &str) -> bool {
    let p_bytes = pattern.as_bytes();
    let t_chars: Vec<char> = text.chars().collect();
    let mut pi: usize = 0;
    let mut ti: usize = 0;
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t_chars.len() {
        if pi < p_bytes.len()
            && (p_bytes[pi] == b'?' || (t_chars[ti].is_ascii() && p_bytes[pi] == t_chars[ti] as u8))
        {
            pi += 1;
            ti += 1;
        } else if pi < p_bytes.len() && p_bytes[pi] == b'*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(saved_pi) = star_pi {
            pi = saved_pi + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p_bytes.len() && p_bytes[pi] == b'*' {
        pi += 1;
    }

    pi == p_bytes.len()
}

#[cfg(test)]
#[path = "../../tests/unit/adoption_selector_tests.rs"]
mod tests;
