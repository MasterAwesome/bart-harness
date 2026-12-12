use serde_json::json;

use super::CellReview;

pub(super) async fn approve(
    review: &mut CellReview<'_, '_>,
    helper: &str,
    command: &str,
    reason: &str,
) -> Result<crate::approval::Outside, String> {
    let context = review.context;
    let Some(gate) = review.gate.as_deref_mut() else {
        return Err("not run: running outside the sandbox requires approval".into());
    };
    if gate.stopped || context.interpreter.is_stopped() {
        return Err("not run: session stopped".into());
    }
    let prompt = format!(
        "Run outside the sandbox ({helper}) in {}\nCommand: {}\nReason: {}\n",
        json!(context.cwd),
        json!(command),
        json!(reason)
    );
    let request = json!({
        "kind": "outside_sandbox",
        "helper": helper,
        "command": command,
        "reason": reason,
        "cwd": context.cwd,
    });
    let outside = gate.check_outside(review.id, request, &prompt).await?;
    if context.interpreter.is_stopped() {
        return Err("not run: session stopped".into());
    }
    Ok(outside)
}

#[cfg(test)]
mod tests;
