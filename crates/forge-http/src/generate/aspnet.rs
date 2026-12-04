//! `.http` requests from an ASP.NET Core project's endpoints, read from its C# sources:
//!
//! - minimal APIs: `app.MapGet("/todos/{id}", …)` (and `MapPost`, `MapPut`, `MapPatch`,
//!   `MapDelete`), with the prefixes of `MapGroup` variables of the same file
//!   (`var todos = app.MapGroup("/todos");`);
//! - controllers: `[Route("api/[controller]")]` on the class and `[HttpGet("{id}")]` (or
//!   `[Route]`) on its actions, with the `[controller]` and `[action]` tokens.
//!
//! Route parameters become variables (`{id:int}` → `{{id}}`). A request that takes a
//! body (`[FromBody] T`, or a minimal API handler's parameter of a type the project
//! declares) gets a JSON skeleton built from that type's properties. The base URL is the
//! first `applicationUrl` of `Properties/launchSettings.json`.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

/// One endpoint found in the sources.
#[derive(Clone, Debug, PartialEq)]
pub struct Endpoint {
    pub method: String,
    /// The route template, from the root: `/api/todos/{id:int}`.
    pub route: String,
    /// The type of its body, when it takes one.
    pub body: Option<String>,
    /// Where it was found, for the request's title: `TodosController.Get`, `Program.cs`.
    pub origin: String,
}

static MAP_CALL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(\w+)\s*\.\s*Map(Get|Post|Put|Patch|Delete)\s*\(\s*@?"([^"]*)"\s*,"#).unwrap());
static MAP_GROUP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?:var|RouteGroupBuilder)\s+(\w+)\s*=\s*(\w+)\s*\.\s*MapGroup\s*\(\s*@?"([^"]*)"\s*\)"#).unwrap());
static CLASS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bclass\s+(\w+?)(Controller)?\b\s*(?:\(|:|\{|where|\n)").unwrap());
static ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\[\s*(Http(Get|Post|Put|Patch|Delete)|Route)\s*(?:\(\s*@?"([^"]*)"[^)]*\))?\s*\]"#).unwrap());
static METHOD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:public|internal)\s+(?:static\s+|virtual\s+|override\s+|async\s+)*[\w<>\[\],.? ]+?\s+(\w+)\s*\(([^)]*)\)").unwrap());
static FROM_BODY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[FromBody\]\s*([\w.<>\[\]?]+)").unwrap());
static PROPERTY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"public\s+(?:required\s+|virtual\s+)*([\w.<>\[\]?, ]+?)\s+(\w+)\s*\{\s*(?:get|init)").unwrap());
static RECORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\brecord\s+(?:class\s+|struct\s+)?(\w+)\s*\(([^)]*)\)").unwrap());
static TYPE_DECL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(?:class|record|struct)\s+(?:class\s+|struct\s+)?(\w+)").unwrap());

/// `text` without comments and with string contents kept (routes live in strings).
fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match (c, chars.peek()) {
            ('"', _) => {
                in_string = true;
                out.push(c);
            }
            ('/', Some('/')) => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            ('/', Some('*')) => {
                chars.next();
                let mut last = ' ';
                for c in chars.by_ref() {
                    if c == '\n' {
                        out.push('\n');
                    }
                    if last == '*' && c == '/' {
                        break;
                    }
                    last = c;
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// Joins route pieces: `/api` + `todos/{id}` → `/api/todos/{id}`.
fn join(prefix: &str, route: &str) -> String {
    let route = route.trim();
    if route.starts_with('/') || route.starts_with("~/") {
        return format!("/{}", route.trim_start_matches('~').trim_start_matches('/'));
    }
    let prefix = prefix.trim_end_matches('/');
    match (prefix.is_empty(), route.is_empty()) {
        (true, true) => "/".into(),
        (true, false) => format!("/{route}"),
        (false, true) => format!("/{}", prefix.trim_start_matches('/')),
        (false, false) => format!("/{}/{route}", prefix.trim_start_matches('/')),
    }
}

/// Joins a minimal API route to its group's prefix: there a leading `/` doesn't leave the
/// group, as it does in a controller's route.
fn join_group(prefix: &str, route: &str) -> String {
    join(prefix, route.trim().trim_start_matches('/'))
}

/// The minimal API endpoints of one file.
pub fn minimal_endpoints(text: &str, file_name: &str, known_types: &HashMap<String, Vec<(String, String)>>) -> Vec<Endpoint> {
    let code = strip_comments(text);
    // Group variables and their full prefixes, in the order they are declared.
    let mut groups: HashMap<String, String> = HashMap::new();
    for captures in MAP_GROUP.captures_iter(&code) {
        let parent = groups.get(&captures[2]).cloned().unwrap_or_default();
        groups.insert(captures[1].to_string(), join_group(&parent, &captures[3]));
    }
    MAP_CALL
        .captures_iter(&code)
        .map(|captures| {
            let prefix = groups.get(&captures[1]).cloned().unwrap_or_default();
            let method = captures[2].to_uppercase();
            let after = captures.get(0).map_or(0, |m| m.end());
            let body = if matches!(method.as_str(), "POST" | "PUT" | "PATCH") { handler_body_type(&code[after..], known_types) } else { None };
            Endpoint { method, route: join_group(&prefix, &captures[3]), body, origin: file_name.to_string() }
        })
        .collect()
}

/// The type of a minimal API handler's body: an explicit `[FromBody] T`, else the first
/// parameter of a type the project declares that isn't a service (a `DbContext`, a
/// repository).
fn handler_body_type(after_call: &str, known_types: &HashMap<String, Vec<(String, String)>>) -> Option<String> {
    let mut lambda = after_call.trim_start();
    for keyword in ["static", "async"] {
        lambda = lambda.strip_prefix(keyword).map(str::trim_start).unwrap_or(lambda);
    }
    let parameters = lambda.strip_prefix('(').and_then(|rest| rest.find(')').map(|end| &rest[..end]))?;
    if let Some(captures) = FROM_BODY.captures(parameters) {
        return Some(captures[1].trim_end_matches('?').to_string());
    }
    parameters.split(',').filter_map(|p| p.split_whitespace().rev().nth(1)).map(|t| t.trim_end_matches('?')).find(|t| {
        let service = ["Db", "Context", "Service", "Repository", "Logger", "Options", "Factory"].iter().any(|s| t.ends_with(s));
        known_types.contains_key(*t) && !service
    }).map(str::to_string)
}

/// The controller endpoints of one file.
pub fn controller_endpoints(text: &str) -> Vec<Endpoint> {
    let code = strip_comments(text);
    let mut endpoints = Vec::new();
    let classes: Vec<(usize, String, bool)> = CLASS.captures_iter(&code).map(|c| (c.get(0).map_or(0, |m| m.start()), c[1].to_string(), c.get(2).is_some())).collect();
    for (index, (start, name, is_controller)) in classes.iter().enumerate() {
        if !is_controller {
            continue;
        }
        let end = classes.get(index + 1).map_or(code.len(), |c| c.0);
        // The class's own attributes: in the lines just above it.
        let head_start = code[..*start].rfind(['}', ';']).map_or(0, |i| i + 1);
        let class_route = ATTRIBUTE.captures_iter(&code[head_start..*start]).find(|c| &c[1] == "Route").and_then(|c| c.get(3).map(|m| m.as_str().to_string())).unwrap_or_default();
        let body = &code[*start..end];
        // Each action: the attributes before a method.
        let mut pending: Vec<(Option<String>, Option<String>)> = Vec::new();
        let mut cursor = 0;
        let mut items: Vec<(usize, bool)> = ATTRIBUTE.find_iter(body).map(|m| (m.start(), true)).chain(METHOD.find_iter(body).map(|m| (m.start(), false))).collect();
        items.sort();
        for (at, is_attribute) in items {
            if at < cursor {
                continue;
            }
            if is_attribute {
                let Some(captures) = ATTRIBUTE.captures(&body[at..]) else { continue };
                cursor = at + captures.get(0).map_or(0, |m| m.len());
                let verb = captures.get(2).map(|m| m.as_str().to_uppercase());
                let route = captures.get(3).map(|m| m.as_str().to_string());
                pending.push((verb, route));
                continue;
            }
            let Some(captures) = METHOD.captures(&body[at..]) else { continue };
            cursor = at + captures.get(0).map_or(0, |m| m.len());
            let attributes = std::mem::take(&mut pending);
            let verbs: Vec<&(Option<String>, Option<String>)> = attributes.iter().filter(|(verb, _)| verb.is_some()).collect();
            if verbs.is_empty() {
                continue;
            }
            let action = &captures[1];
            let route_attribute = attributes.iter().find(|(verb, _)| verb.is_none()).and_then(|(_, route)| route.clone());
            let body_type = FROM_BODY.captures(&captures[2]).map(|c| c[1].trim_end_matches('?').to_string());
            for (verb, route) in verbs {
                let route = route.clone().or_else(|| route_attribute.clone()).unwrap_or_default();
                let full = join(&class_route, &route).replace("[controller]", name).replace("[action]", action);
                let method = verb.clone().unwrap_or_default();
                let body = body_type.clone().filter(|_| matches!(method.as_str(), "POST" | "PUT" | "PATCH"));
                endpoints.push(Endpoint { method, route: full, body, origin: format!("{name}Controller.{action}") });
            }
        }
    }
    endpoints
}

/// The types the sources declare, with their properties (type, name).
pub fn declared_types(text: &str) -> HashMap<String, Vec<(String, String)>> {
    let code = strip_comments(text);
    let mut types: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for captures in RECORD.captures_iter(&code) {
        let properties = captures[2]
            .split(',')
            .filter_map(|p| {
                let p = p.split('=').next().unwrap_or(p).trim();
                let mut words = p.rsplitn(2, char::is_whitespace);
                let name = words.next()?.trim();
                let kind = words.next()?.trim();
                (!name.is_empty() && !kind.is_empty()).then(|| (kind.to_string(), name.to_string()))
            })
            .collect();
        types.insert(captures[1].to_string(), properties);
    }
    let declarations: Vec<(usize, String)> = TYPE_DECL.captures_iter(&code).map(|c| (c.get(0).map_or(0, |m| m.start()), c[1].to_string())).collect();
    for (index, (start, name)) in declarations.iter().enumerate() {
        let end = declarations.get(index + 1).map_or(code.len(), |d| d.0);
        let properties: Vec<(String, String)> = PROPERTY.captures_iter(&code[*start..end]).map(|c| (c[1].trim().to_string(), c[2].to_string())).collect();
        let entry = types.entry(name.clone()).or_default();
        for property in properties {
            if !entry.iter().any(|(_, n)| *n == property.1) {
                entry.push(property);
            }
        }
    }
    types
}

/// A JSON value for a C# type.
fn sample(kind: &str, types: &HashMap<String, Vec<(String, String)>>, depth: usize) -> Value {
    let kind = kind.trim().trim_end_matches('?');
    let element = kind
        .strip_suffix("[]")
        .or_else(|| ["List<", "IList<", "IEnumerable<", "ICollection<", "IReadOnlyList<", "IReadOnlyCollection<", "HashSet<"].iter().find_map(|p| kind.strip_prefix(p)).and_then(|k| k.strip_suffix('>')));
    if let Some(element) = element {
        return json!([sample(element, types, depth + 1)]);
    }
    let simple = kind.rsplit('.').next().unwrap_or(kind);
    match simple {
        "string" | "String" => json!("string"),
        "int" | "long" | "short" | "byte" | "Int32" | "Int64" | "uint" | "ulong" => json!(0),
        "decimal" | "double" | "float" | "Decimal" | "Double" | "Single" => json!(0.0),
        "bool" | "Boolean" => json!(false),
        "DateTime" | "DateTimeOffset" => json!("2024-01-01T00:00:00Z"),
        "DateOnly" => json!("2024-01-01"),
        "TimeOnly" | "TimeSpan" => json!("00:00:00"),
        "Guid" => json!("00000000-0000-0000-0000-000000000000"),
        _ => match types.get(simple) {
            Some(properties) if depth < 3 => {
                let mut object = Map::new();
                for (kind, name) in properties {
                    object.insert(camel_case(name), sample(kind, types, depth + 1));
                }
                Value::Object(object)
            }
            _ => json!({}),
        },
    }
}

/// `IsComplete` → `isComplete`, as System.Text.Json writes it by default.
fn camel_case(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// `/todos/{id:int}/{slug?}` → `/todos/{{id}}/{{slug}}`, and the variables in it.
fn route_template(route: &str) -> (String, Vec<(String, String)>) {
    let mut out = String::new();
    let mut variables = Vec::new();
    let mut rest = route;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let Some(close) = rest[open..].find('}') else { break };
        let inner = &rest[open + 1..open + close];
        let name = inner.trim_start_matches('*').split([':', '=', '?']).next().unwrap_or(inner).trim();
        let constraint = inner.split(':').nth(1).unwrap_or_default();
        let example = if ["int", "long", "decimal", "double", "float"].iter().any(|c| constraint.starts_with(c)) {
            "1"
        } else if constraint.starts_with("guid") {
            "00000000-0000-0000-0000-000000000000"
        } else if constraint.starts_with("bool") {
            "true"
        } else if name.to_ascii_lowercase().ends_with("id") {
            "1"
        } else {
            "value"
        };
        let _ = write!(out, "{{{{{name}}}}}");
        variables.push((name.to_string(), example.to_string()));
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    (out, variables)
}

/// The base URL a project runs at: the first `applicationUrl` of its launch profiles,
/// preferring `http://` (no development certificate to trust).
pub fn base_url(project_dir: &Path) -> String {
    let file = project_dir.join("Properties").join("launchSettings.json");
    let urls: Vec<String> = std::fs::read_to_string(file)
        .ok()
        .and_then(|text| serde_json_lenient::from_str::<Value>(&text).ok())
        .and_then(|json| json.get("profiles").and_then(Value::as_object).cloned())
        .into_iter()
        .flat_map(|profiles| profiles.into_iter().map(|(_, profile)| profile))
        .filter_map(|profile| profile.get("applicationUrl").and_then(Value::as_str).map(str::to_string))
        .flat_map(|urls| urls.split(';').map(|u| u.trim().to_string()).collect::<Vec<_>>())
        .collect();
    urls.iter().find(|u| u.starts_with("http://")).or(urls.first()).cloned().unwrap_or_else(|| "http://localhost:5000".into()).trim_end_matches('/').to_string()
}

/// Whether a project file is an ASP.NET Core one.
pub fn is_web_project(project_file_text: &str) -> bool {
    project_file_text.contains("Microsoft.NET.Sdk.Web") || project_file_text.contains("Microsoft.AspNetCore.App")
}

/// The project's C# files, without `bin` and `obj`.
fn sources(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(folder) = pending.pop() {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                if !matches!(name.as_str(), "bin" | "obj" | "node_modules" | ".git") && !name.starts_with('.') {
                    pending.push(path);
                }
            } else if name.ends_with(".cs") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// The `.http` file for the project in `project_dir` (named `name`), and how many
/// endpoints it has.
pub fn to_http(project_dir: &Path, name: &str) -> (String, usize) {
    let texts: Vec<(PathBuf, String)> = sources(project_dir).into_iter().filter_map(|p| Some((p.clone(), std::fs::read_to_string(&p).ok()?))).collect();
    let mut types: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for (_, text) in &texts {
        for (name, properties) in declared_types(text) {
            types.entry(name).or_default().extend(properties);
        }
    }
    let mut endpoints = Vec::new();
    for (path, text) in &texts {
        let file_name = path.strip_prefix(project_dir).unwrap_or(path).to_string_lossy().into_owned();
        endpoints.extend(minimal_endpoints(text, &file_name, &types));
        endpoints.extend(controller_endpoints(text));
    }
    (render(name, &base_url(project_dir), &endpoints, &types), endpoints.len())
}

/// Writes the requests for `endpoints`.
pub fn render(name: &str, base_url: &str, endpoints: &[Endpoint], types: &HashMap<String, Vec<(String, String)>>) -> String {
    let mut variables: BTreeMap<String, String> = BTreeMap::new();
    let mut requests = String::new();
    for endpoint in endpoints {
        let (route, route_variables) = route_template(&endpoint.route);
        for (variable, example) in route_variables {
            variables.entry(variable).or_insert(example);
        }
        let _ = writeln!(requests, "### {} {} ({})", endpoint.method, endpoint.route, endpoint.origin);
        let _ = writeln!(requests, "{} {{{{baseUrl}}}}{route}", endpoint.method);
        match &endpoint.body {
            Some(kind) => {
                let _ = writeln!(requests, "Content-Type: application/json\n\n{}", serde_json::to_string_pretty(&sample(kind, types, 0)).unwrap_or_default());
            }
            None => {
                let _ = writeln!(requests, "Accept: application/json");
            }
        }
        requests.push('\n');
    }
    let mut out = format!("# The endpoints of {name}, found in its sources by Forge.\n\n@baseUrl = {base_url}\n");
    for (variable, example) in &variables {
        let _ = writeln!(out, "@{variable} = {example}");
    }
    out.push('\n');
    out.push_str(requests.trim_end());
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROGRAM: &str = r#"
var builder = WebApplication.CreateBuilder(args);
var app = builder.Build();

app.MapGet("/", () => "Hello");
// app.MapGet("/commented", () => 1);
var todos = app.MapGroup("/todos");
todos.MapGet("/{id:int}", async (int id, TodoDb db) => await db.Todos.FindAsync(id));
todos.MapPost("/", async (Todo todo, TodoDb db) => { db.Add(todo); });
var admin = todos.MapGroup("admin");
admin.MapDelete("{id}", (int id) => Results.NoContent());
app.Run();

record Todo(int Id, string Name, bool IsComplete, List<string> Tags);
class TodoDb : DbContext { public DbSet<Todo> Todos { get; set; } }
"#;

    const CONTROLLER: &str = r#"
[ApiController]
[Route("api/[controller]")]
public class OrdersController : ControllerBase
{
    [HttpGet]
    public IEnumerable<Order> GetAll() => [];

    [HttpGet("{id:guid}")]
    public ActionResult<Order> Get(Guid id) => NotFound();

    [HttpPost]
    public IActionResult Create([FromBody] Order order) => Ok();

    [HttpPut("/v2/orders/{id}")]
    public async Task<IActionResult> Replace(int id, [FromBody] Order order) => Ok();

    private void Helper() { }
}

public class Order
{
    public Guid Id { get; set; }
    public required string Customer { get; init; }
    public decimal Total { get; set; }
}
"#;

    #[test]
    fn finds_minimal_api_endpoints() {
        let types = declared_types(PROGRAM);
        let endpoints = minimal_endpoints(PROGRAM, "Program.cs", &types);
        let found: Vec<(&str, &str, Option<&str>)> = endpoints.iter().map(|e| (e.method.as_str(), e.route.as_str(), e.body.as_deref())).collect();
        assert_eq!(found, [("GET", "/", None), ("GET", "/todos/{id:int}", None), ("POST", "/todos", Some("Todo")), ("DELETE", "/todos/admin/{id}", None)]);
    }

    #[test]
    fn finds_controller_endpoints() {
        let endpoints = controller_endpoints(CONTROLLER);
        let found: Vec<(&str, &str, Option<&str>, &str)> = endpoints.iter().map(|e| (e.method.as_str(), e.route.as_str(), e.body.as_deref(), e.origin.as_str())).collect();
        assert_eq!(
            found,
            [
                ("GET", "/api/Orders", None, "OrdersController.GetAll"),
                ("GET", "/api/Orders/{id:guid}", None, "OrdersController.Get"),
                ("POST", "/api/Orders", Some("Order"), "OrdersController.Create"),
                ("PUT", "/v2/orders/{id}", Some("Order"), "OrdersController.Replace"),
            ]
        );
    }

    #[test]
    fn writes_requests_with_bodies() {
        let mut types = declared_types(PROGRAM);
        types.extend(declared_types(CONTROLLER));
        let mut endpoints = minimal_endpoints(PROGRAM, "Program.cs", &types);
        endpoints.extend(controller_endpoints(CONTROLLER));
        let http = render("Api", "http://localhost:5080", &endpoints, &types);
        assert!(http.contains("@baseUrl = http://localhost:5080\n@id = 1\n"), "{http}");
        assert!(http.contains("POST {{baseUrl}}/todos\nContent-Type: application/json\n\n{\n  \"id\": 0,\n  \"name\": \"string\",\n  \"isComplete\": false,\n  \"tags\": [\n    \"string\"\n  ]\n}"), "{http}");
        assert!(http.contains("{\n  \"id\": \"00000000-0000-0000-0000-000000000000\",\n  \"customer\": \"string\",\n  \"total\": 0.0\n}"), "{http}");
        assert!(http.contains("GET {{baseUrl}}/api/Orders/{{id}}\n"));
        assert_eq!(crate::parse::requests(&http).len(), endpoints.len());
    }

    #[test]
    fn reads_the_launch_profile_url() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("Properties")).unwrap();
        std::fs::write(
            dir.path().join("Properties/launchSettings.json"),
            r#"{ "profiles": { "https": { "commandName": "Project", "applicationUrl": "https://localhost:7001;http://localhost:5001" } } }"#,
        )
        .unwrap();
        assert_eq!(base_url(dir.path()), "http://localhost:5001");
        assert_eq!(base_url(Path::new("/nowhere")), "http://localhost:5000");
    }
}
