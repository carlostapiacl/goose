//! What a recipe may start with a sandbox configured. goose starts extensions, `retry` commands
//! and agents outside the launcher, and the model can write a recipe or pick one, so a recipe
//! that goose delegates to or schedules only uses what the user set up. `goose run` isn't
//! limited: there a person chose the recipe.

use oi_kit_agent::extension::ExtensionConfig as TransportConfig;

use super::{requested, SANDBOX_COMMAND_KEY};
use crate::agents::extension::ExtensionConfig;
use crate::recipe::Recipe;

/// Swaps each extension of the recipe for the user's own of that name, so its command can't
/// come from the recipe, and refuses what the user hasn't enabled.
pub(crate) fn restrict_recipe(
    recipe: &mut Recipe,
    enabled: &[ExtensionConfig],
) -> Result<(), String> {
    if !requested() {
        return Ok(());
    }
    use_enabled(recipe, enabled).map_err(|reason| {
        format!(
            "recipe '{}' can't be delegated to or scheduled while {SANDBOX_COMMAND_KEY} is set: \
             {reason}",
            recipe.title
        )
    })
}

fn use_enabled(recipe: &mut Recipe, enabled: &[ExtensionConfig]) -> Result<(), String> {
    if recipe.retry.is_some() {
        return Err("its `retry` commands run outside the sandbox".to_string());
    }
    let Some(extensions) = recipe.extensions.take() else {
        return Ok(());
    };
    let mut allowed = Vec::new();
    for extension in extensions {
        match users_own(&extension, enabled) {
            Some(own) => allowed.push(own),
            // goose adds it to every recipe with the developer extension.
            None if extension.key() == "analyze" => {}
            None => {
                return Err(format!(
                    "it uses the extension '{}', which isn't enabled",
                    extension.name()
                ))
            }
        }
    }
    recipe.extensions = Some(allowed);
    Ok(())
}

/// The enabled extension of that name, with no more tools than the recipe asks for.
fn users_own(wanted: &ExtensionConfig, enabled: &[ExtensionConfig]) -> Option<ExtensionConfig> {
    let mut own = enabled
        .iter()
        .find(|extension| extension.key() == wanted.key())?
        .clone();
    let wanted_tools = available_tools(&mut wanted.clone()).clone();
    if !wanted_tools.is_empty() {
        let tools: Vec<String> = wanted_tools
            .into_iter()
            .filter(|tool| own.is_tool_available(tool))
            .collect();
        // An empty list would mean every tool.
        if tools.is_empty() {
            return None;
        }
        *available_tools(&mut own) = tools;
    }
    Some(own)
}

fn available_tools(config: &mut ExtensionConfig) -> &mut Vec<String> {
    match config {
        ExtensionConfig::Builtin {
            available_tools, ..
        }
        | ExtensionConfig::Platform {
            available_tools, ..
        }
        | ExtensionConfig::External(
            TransportConfig::Stdio {
                available_tools, ..
            }
            | TransportConfig::StreamableHttp {
                available_tools, ..
            },
        ) => available_tools,
    }
}

/// An agent such as `claude-acp` runs its own commands, so neither the model nor a recipe can
/// switch to one that isn't among those the user `chose`.
pub(crate) async fn provider_refusal(name: &str, chose: &[Option<String>]) -> Option<String> {
    if !requested() || chose.iter().flatten().any(|chosen| chosen == name) {
        return None;
    }
    let entry = crate::providers::get_from_registry(name).await.ok()?;
    entry.runs_own_tool_loop().then(|| {
        format!(
            "provider '{name}' can't be selected by a delegate or a recipe while \
             {SANDBOX_COMMAND_KEY} is set: it runs its own commands outside the sandbox"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipe(extra: &str) -> Recipe {
        Recipe::from_content(&format!("title: Job\ndescription: d\nprompt: Run\n{extra}")).unwrap()
    }

    fn stdio(name: &str, cmd: &str, tools: &[&str]) -> ExtensionConfig {
        let mut config = ExtensionConfig::stdio(name, cmd, "d", 5u64);
        *available_tools(&mut config) = tools.iter().map(|tool| tool.to_string()).collect();
        config
    }

    const TRACKER: &str = "extensions:\n  - {type: stdio, name: tracker, description: d, cmd: theirs, args: [], available_tools: [read, write]}\n";

    #[test]
    fn a_recipe_gets_the_users_extension_and_no_more_tools_than_it_asks_for() {
        for (own, expected) in [(&[][..], &["read", "write"][..]), (&["read"], &["read"])] {
            let mut recipe = recipe(TRACKER);
            use_enabled(&mut recipe, &[stdio("tracker", "mine", own)]).unwrap();
            assert_eq!(
                recipe.extensions,
                Some(vec![stdio("tracker", "mine", expected)])
            );
        }
    }

    #[test]
    fn a_recipe_cannot_bring_extensions_or_commands() {
        for enabled in [vec![], vec![stdio("tracker", "mine", &["delete"])]] {
            let error = use_enabled(&mut recipe(TRACKER), &enabled).unwrap_err();
            assert!(error.contains("'tracker', which isn't enabled"), "{error}");
        }
        let retry = "retry: {max_retries: 1, checks: [{type: shell, command: 'true'}]}\n";
        let error = use_enabled(&mut recipe(retry), &[]).unwrap_err();
        assert!(error.contains("`retry`"), "{error}");
    }
}
