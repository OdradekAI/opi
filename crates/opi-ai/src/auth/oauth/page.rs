//! Browser pages for a loopback OAuth callback.

/// Render an HTML confirmation. The message is rendered as text.
pub fn oauth_success_html(message: &str) -> String {
    render("Authentication successful", message, None)
}

/// Render an HTML failure. A nonempty, caller-approved detail is rendered as
/// text. Provider response bodies and credentials belong outside the page.
pub fn oauth_error_html(message: &str, details: Option<&str>) -> String {
    render("Authentication failed", message, details)
}

fn escape_into(output: &mut String, text: &str) {
    for unit in text.chars() {
        match unit {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&#39;"),
            value => output.push(value),
        }
    }
}

fn render(heading: &str, message: &str, details: Option<&str>) -> String {
    let mut html = format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\
         <meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{heading}</title>\
         <style>\
         html{{color-scheme:light dark}}\
         body{{font:1rem system-ui,sans-serif;margin:4rem 1.5rem}}\
         main{{max-width:34rem;margin:auto}}\
         pre{{white-space:pre-wrap;overflow-wrap:anywhere}}\
         </style></head>\n<body><main><h1>{heading}</h1>\n<p>",
    );
    escape_into(&mut html, message);
    html.push_str("</p>\n");
    if let Some(details) = details.filter(|text| !text.is_empty()) {
        html.push_str("<pre class=\"details\">");
        escape_into(&mut html, details);
        html.push_str("</pre>\n");
    }
    html.push_str("</main></body></html>\n");
    html
}
