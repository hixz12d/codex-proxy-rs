//! 按关键词判定单次回答，并汇总单题与整轮结果
//!
//! 只做纯函数判定，不访问存储或上游

use crate::model::iq_probe::{
    IqProbeAttemptVerdict, IqProbeOutcome, IqProbeQuestionResult, IqProbeQuestionVerdict,
};

/// 命中算对关键词且没命中算错关键词为对，反之为错；两者都命中或都没命中为不确定
pub(crate) fn judge(
    answer: &str,
    pass_keywords: &[String],
    fail_keywords: &[String],
) -> IqProbeAttemptVerdict {
    let answer = answer.to_lowercase();
    let pass = pass_keywords
        .iter()
        .any(|keyword| contains_keyword(&answer, keyword));
    let fail = fail_keywords
        .iter()
        .any(|keyword| contains_keyword(&answer, keyword));
    match (pass, fail) {
        (true, false) => IqProbeAttemptVerdict::Pass,
        (false, true) => IqProbeAttemptVerdict::Fail,
        _ => IqProbeAttemptVerdict::Unclear,
    }
}

/// 仅在上游缺少明确分类时按完整消息兜底，限流响应不能仅凭文案升级为过载
pub(super) fn overloaded(
    code: Option<&str>,
    kind: Option<&str>,
    status: Option<u16>,
    message: &str,
) -> bool {
    let code = code.map(str::trim).filter(|value| !value.is_empty());
    let kind = kind.map(str::trim).filter(|value| !value.is_empty());
    [code, kind].into_iter().flatten().any(|value| {
        value.eq_ignore_ascii_case("server_is_overloaded")
            || value.eq_ignore_ascii_case("overloaded_error")
    }) || (code.is_none()
        && kind.is_none()
        && status != Some(429)
        && message.trim() == "Our servers are currently overloaded. Please try again later.")
}

/// 持续过载中断整轮，不能把之前某题的答错当成一次完整不及格
pub(crate) fn round_outcome(questions: &[IqProbeQuestionResult]) -> IqProbeOutcome {
    let has = |verdict| questions.iter().any(|question| question.verdict == verdict);
    if questions.is_empty() || questions.iter().any(|question| question.overloaded) {
        IqProbeOutcome::Error
    } else if has(IqProbeQuestionVerdict::Failed) {
        IqProbeOutcome::Failed
    } else if has(IqProbeQuestionVerdict::Error) {
        IqProbeOutcome::Error
    } else if has(IqProbeQuestionVerdict::PassedAfterRetry) {
        IqProbeOutcome::PassedAfterRetry
    } else {
        IqProbeOutcome::Passed
    }
}

/// `answer` 已转小写
///
/// 纯英文数字关键词按整词匹配，避免 `know` 命中 `no`
/// 含中文、空格或符号的关键词按包含匹配，中文没有词边界
fn contains_keyword(answer: &str, keyword: &str) -> bool {
    let keyword = keyword.trim().to_lowercase();
    if keyword.is_empty() {
        return false;
    }
    if !keyword.chars().all(|ch| ch.is_ascii_alphanumeric()) {
        return answer.contains(&keyword);
    }
    answer.match_indices(&keyword).any(|(start, matched)| {
        let before = answer[..start].chars().next_back();
        let after = answer[start + matched.len()..].chars().next();
        !before.is_some_and(|ch| ch.is_ascii_alphanumeric())
            && !after.is_some_and(|ch| ch.is_ascii_alphanumeric())
    })
}
