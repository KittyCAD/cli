use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Read;
use std::io::Write;

use anyhow::Result;
use anyhow::anyhow;
use clap::Parser;
use reqwest::header::CONTENT_TYPE;
use serde::Deserialize;
use serde::Serialize;

/// Makes an authenticated HTTP request to the Zoo API and prints the response.
///
/// The endpoint argument should be a path of a Zoo API endpoint.
///
/// The default HTTP request method is "GET" normally and "POST" if any parameters
/// were added. Override the method with `--method`.
///
/// Pass one or more `-f/--raw-field` values in "key=value" format to add static string
/// parameters to the request payload. To add non-string or otherwise dynamic values, see
/// `--field` below. Note that adding request parameters will automatically switch the
/// request method to POST. To send the parameters as a GET query string instead, use
/// `--method GET`.
///
/// The `-F/--field` flag has magic type conversion based on the format of the value:
///
/// - literal values "true", "false", "null", and integer/float numbers get converted to
///   appropriate JSON types;
/// - if the value starts with "@", the rest of the value is interpreted as a
///   filename to read the value from. Pass "-" to read from standard input.
///
/// Raw request body may be passed from the outside via a file specified by `--input`.
/// Pass "-" to read from standard input. In this mode, parameters specified via
/// `--field` flags are serialized into URL query parameters.
///
/// In `--paginate` mode, all pages of results will sequentially be requested until
/// there are no more pages of results.
#[derive(Parser, Debug, Clone)]
#[clap(verbatim_doc_comment)]
pub struct CmdApi {
    /// The endpoint to request.
    #[clap(name = "endpoint", required = true)]
    pub endpoint: String,

    /// The HTTP method for the request.
    #[clap(short = 'X', long)]
    pub method: Option<http::method::Method>,

    /// Make additional HTTP requests to fetch all pages of results.
    #[clap(long, conflicts_with = "input")]
    pub paginate: bool,

    /// Add a typed parameter in key=value format.
    #[clap(short = 'F', long)]
    pub field: Vec<String>,

    /// Add a string parameter in key=value format.
    #[clap(short = 'f', long)]
    pub raw_field: Vec<String>,

    /// The file to use as body for the HTTP request (use "-" to read from standard input).
    #[clap(long, default_value = "", conflicts_with = "paginate")]
    pub input: String,

    /// Include HTTP response headers in the output.
    #[clap(short, long)]
    pub include: bool,

    /// Add a HTTP request header in `key:value` format.
    #[clap(short = 'H', long)]
    pub header: Vec<String>,
}

/// The JSON type for a paginated response.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PaginatableResponse {
    /// The items in the response.
    pub items: Vec<serde_json::Value>,
    /// The pagination information for the response.
    pub next_page: Option<String>,
}

#[async_trait::async_trait(?Send)]
impl crate::cmd::Command for CmdApi {
    async fn run(&self, ctx: &mut crate::context::Context) -> Result<()> {
        // Let's get the api client.
        let client = ctx.api_client("")?;

        // Make sure the endpoint starts with a slash.
        let mut endpoint = self.endpoint.to_string();
        if !self.endpoint.starts_with('/') {
            endpoint = format!("/{endpoint}");
        }

        // Parse the fields.
        let params = self.parse_fields(ctx)?;

        // Set them as our body if they exist.
        let query_fields = self.method == Some(http::Method::GET) && self.input.is_empty();
        let mut b = String::new();
        if !params.is_empty() && !query_fields {
            b = serde_json::to_string(&params)?;
        }

        let mut bytes = b.as_bytes().to_vec();

        // If they didn't specify the method and we have parameters, we'l
        // assume they want to use POST.
        let method = if let Some(m) = &self.method {
            m.clone()
        } else if !params.is_empty() {
            http::method::Method::POST
        } else {
            http::method::Method::GET
        };

        if self.paginate && method != http::method::Method::GET {
            return Err(anyhow!("the `--paginate` option is not supported for non-GET requests",));
        }

        // Parse the input file.
        if !self.input.is_empty() {
            // Read the input file.

            let mut buf = Vec::new();
            if self.input == "-" {
                // Read from stdin.
                ctx.io.stdin.read_to_end(&mut buf)?;
            } else {
                let mut input_file = std::fs::File::open(&self.input)?;
                input_file.read_to_end(&mut buf)?;
            }

            // Set this as our body.
            bytes.clone_from(&buf);

            // Set our params to the query string.
            if !params.is_empty() {
                let mut query_string = String::new();
                for (key, value) in &params {
                    if !query_string.is_empty() {
                        query_string.push('&');
                    }
                    write!(query_string, "{key}={value}")?;
                }

                endpoint = add_query_string(&endpoint, &query_string);
            }
        }

        // Make the request.
        let mut has_next_page = true;
        let mut json_result: Option<serde_json::Value> = None;
        let mut text_result: Option<String> = None;
        let mut page_results: Vec<serde_json::Value> = Vec::new();
        while has_next_page {
            let body = if bytes.is_empty() {
                None
            } else {
                Some(reqwest::Body::from(bytes.clone()))
            };

            let mut req = client.request_raw(method.clone(), &endpoint, body).await?;

            if query_fields {
                for (key, value) in &params {
                    let text = value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string());
                    req = kittycad::RequestBuilder(req.0.query(&[(key, text)]));
                }
            }
            // Let's add our headers.
            let headers = self.parse_headers()?;
            if !headers.is_empty() {
                for (key, value) in headers {
                    req = kittycad::RequestBuilder(req.0.header(key, value));
                }
            }

            let resp = req.0.send().await?;
            let status = resp.status();
            let content_type = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();

            // Print the response headers if requested.
            if self.include {
                writeln!(ctx.io.out, "{:?} {}", resp.version(), resp.status())?;
                print_headers(ctx, resp.headers())?;
            }

            if status == 204 {
                return Ok(());
            }

            if !status.is_success() {
                let body = resp.text().await?;
                return Err(if body.is_empty() {
                    anyhow!("{status}")
                } else {
                    anyhow!("{status}: {body}")
                });
            }

            if self.paginate {
                let mut page: PaginatableResponse = resp.json().await?;

                if !page.items.is_empty() {
                    page_results.append(&mut page.items);
                }

                match page.next_page {
                    Some(next_page) => {
                        endpoint = add_query_string(&endpoint, &format!("page_token={next_page}"));
                    }
                    None => {
                        has_next_page = false;
                    }
                }
            } else {
                let body_bytes = resp.bytes().await?;
                match serde_json::from_slice::<serde_json::Value>(&body_bytes) {
                    Ok(value) => {
                        json_result = Some(value);
                    }
                    Err(parse_err) => {
                        if content_type.contains("json") && !body_bytes.is_empty() {
                            return Err(parse_err.into());
                        }

                        let text = String::from_utf8_lossy(&body_bytes).to_string();
                        text_result = Some(text);
                    }
                }
                has_next_page = false;
            }
        }

        if self.paginate {
            json_result = Some(serde_json::Value::Array(page_results));
        }

        if let Some(json) = json_result {
            ctx.io.write_output_json(&json)?;
        } else if let Some(text) = text_result {
            writeln!(ctx.io.out, "{text}")?;
        }

        Ok(())
    }
}

impl CmdApi {
    fn parse_headers(&self) -> Result<HashMap<String, String>> {
        let mut headers: HashMap<String, String> = HashMap::new();

        for h in self.header.iter() {
            let mut parts = h.splitn(2, ':');
            let key = parts.next().ok_or_else(|| anyhow!("missing key in --header"))?;
            let value = parts.next().ok_or_else(|| anyhow!("missing value in --header"))?;

            headers.insert(key.to_string(), value.to_string());
        }

        Ok(headers)
    }

    fn parse_fields(&self, ctx: &mut crate::context::Context) -> Result<HashMap<String, serde_json::Value>> {
        let mut params: HashMap<String, serde_json::Value> = HashMap::new();

        // Parse the raw fields.
        // These are always added as strings.
        for f in self.raw_field.iter() {
            let mut parts = f.splitn(2, '=');
            let key = parts.next().ok_or_else(|| anyhow!("missing key in --raw-field"))?;
            let value = parts.next().ok_or_else(|| anyhow!("missing value in --raw-field"))?;

            params.insert(key.to_string(), serde_json::Value::String(value.to_string()));
        }

        // Parse the typed fields.
        for t in self.field.iter() {
            let mut parts = t.splitn(2, '=');
            let key = parts.next().ok_or_else(|| anyhow!("missing key in --field"))?;
            let value = parts.next().ok_or_else(|| anyhow!("missing value in --field"))?;

            // See if value parses as an integer.
            if let Ok(i) = value.parse::<i64>() {
                params.insert(key.to_string(), serde_json::Value::Number(i.into()));
                continue;
            }

            // See if value parses as a float.
            if let Ok(f) = value.parse::<f64>() {
                let num = serde_json::Number::from_f64(f).ok_or_else(|| anyhow!("invalid float {f}"))?;
                params.insert(key.to_string(), serde_json::Value::Number(num));
                continue;
            }

            // Check the rest.
            let value = match value {
                "true" => serde_json::Value::Bool(true),
                "false" => serde_json::Value::Bool(false),
                "null" => serde_json::Value::Null,
                _ => {
                    // Check if we have a file.
                    if value.starts_with('@') {
                        let filename = value.trim_start_matches('@');
                        let mut file = std::fs::File::open(filename)?;
                        let mut contents = String::new();
                        file.read_to_string(&mut contents)?;
                        serde_json::Value::String(contents)
                    } else if value == "-" {
                        // Read from stdin.
                        let mut contents = String::new();
                        ctx.io.stdin.read_to_string(&mut contents)?;
                        serde_json::Value::String(contents)
                    } else {
                        serde_json::Value::String(value.to_string())
                    }
                }
            };

            params.insert(key.to_string(), value);
        }

        Ok(params)
    }
}

fn print_headers(ctx: &mut crate::context::Context, headers: &reqwest::header::HeaderMap) -> Result<()> {
    let mut names: Vec<String> = headers.keys().map(|k| k.as_str().to_string()).collect();
    names.sort_by_key(|a| a.to_lowercase());

    let cs = ctx.io.color_scheme();

    let mut tw = tabwriter::TabWriter::new(vec![]);
    for name in names {
        if name.to_lowercase() == "status" {
            continue;
        }

        let value = headers.get(name.as_str()).unwrap();

        writeln!(tw, "{}:\t{:?}", cs.cyan(&name), value)?;
    }

    tw.flush()?;

    let table = String::from_utf8(tw.into_inner()?)?;
    writeln!(ctx.io.out, "{table}")?;

    Ok(())
}

fn add_query_string(endpoint: &str, query_string: &str) -> String {
    if endpoint.contains('?') {
        format!("{endpoint}&{query_string}")
    } else {
        format!("{endpoint}?{query_string}")
    }
}

#[cfg(test)]
mod test {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn test_add_query_string() {
        let mut endpoint = "https://api.github.com/users/octocat/repos";
        let mut query_string = "page=2&per_page=100";

        let mut result = add_query_string(endpoint, query_string);
        let mut expected = "https://api.github.com/users/octocat/repos?page=2&per_page=100";
        assert_eq!(result, expected);

        endpoint = "https://api.github.com/users/octocat/repos?page=2&per_page=100";
        query_string = "foo=bar";

        result = add_query_string(endpoint, query_string);
        expected = "https://api.github.com/users/octocat/repos?page=2&per_page=100&foo=bar";
        assert_eq!(result, expected);
    }
}
