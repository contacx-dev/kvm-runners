//! Renders the templates in `assets/`.

use anyhow::{Context, Result};
use minijinja::syntax::SyntaxConfig;
use minijinja::{Environment, UndefinedBehavior, Value};

/// Renders a template. The ending of `name` sets the escaping: values in `.xml`
/// templates are escaped for XML. A missing value is an error.
pub fn render(name: &str, template: &str, values: Value) -> Result<String> {
    let render = || -> Result<String, minijinja::Error> {
        let mut env = Environment::new();
        env.set_undefined_behavior(UndefinedBehavior::Strict);
        env.set_syntax(
            SyntaxConfig::builder()
                .trim_blocks(true)
                .lstrip_blocks(true)
                .keep_trailing_newline(true)
                .build()?,
        );
        env.render_named_str(name, template, values)
    };
    render().with_context(|| format!("can't render {name}"))
}

#[cfg(test)]
mod tests {
    use minijinja::context;

    use super::*;

    #[test]
    fn xml_values_are_escaped() {
        let values = context! { v => "<a & 'b' \"c\">" };
        let xml = render("x.xml", "<x v='{{ v }}'/>\n", values.clone()).unwrap();
        assert!(!xml.contains("<a") && !xml.contains("'b'"), "{xml}");
        assert!(
            xml.contains("&lt;a &amp; ") && xml.ends_with("/>\n"),
            "{xml}"
        );
        let text = render("x.hcl", "{{ v }}", values).unwrap();
        assert_eq!(text, "<a & 'b' \"c\">");
    }

    #[test]
    fn missing_values_are_errors() {
        assert!(render("x.hcl", "{{ nothing }}", context! {}).is_err());
    }
}
