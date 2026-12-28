//! End-to-end tests over real HTTP against `fluxolap_api::router`.

use reqwest::{Client, Response, StatusCode};
use serde_json::{json, Value};

struct Api {
    base: String,
    client: Client,
}

impl Api {
    async fn spawn() -> Self {
        Self::spawn_state(fluxolap_engine::AppState::new()).await
    }

    async fn spawn_state(state: fluxolap_engine::AppState) -> Self {
        let app = fluxolap_api::router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { base: format!("http://{addr}/api/v1"), client: Client::new() }
    }

    async fn send(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Response {
        let mut req = self.client.request(method, format!("{}{path}", self.base));
        if let Some(body) = body {
            req = req.json(&body);
        }
        req.send().await.unwrap()
    }

    async fn get(&self, path: &str) -> Response {
        self.send(reqwest::Method::GET, path, None).await
    }
    async fn post(&self, path: &str, body: Value) -> Response {
        self.send(reqwest::Method::POST, path, Some(body)).await
    }
    async fn put(&self, path: &str, body: Value) -> Response {
        self.send(reqwest::Method::PUT, path, Some(body)).await
    }
    async fn patch(&self, path: &str, body: Value) -> Response {
        self.send(reqwest::Method::PATCH, path, Some(body)).await
    }
    async fn delete(&self, path: &str) -> Response {
        self.send(reqwest::Method::DELETE, path, None).await
    }

    /// Creates database `Sales` with a `Region` dimension (North, South,
    /// Total = North + 2*South) and a `Month` dimension (Jan, Feb,
    /// Q1 = Jan + Feb), and a cube `Revenue` over both. Element ids follow
    /// creation order per dimension: Total 0, North 1, South 2; Jan 0,
    /// Feb 1, Q1 2. Returns the `Region` dimension's and the cube's URL
    /// paths.
    async fn fixture(&self) -> (String, String) {
        assert_eq!(self.post("/databases", json!({"name": "Sales"})).await.status(), StatusCode::CREATED);
        let region = self.post("/databases/0/dimensions", json!({"name": "Region"})).await.json::<Value>().await.unwrap()["id"].clone();
        let month = self.post("/databases/0/dimensions", json!({"name": "Month"})).await.json::<Value>().await.unwrap()["id"].clone();
        let r = self
            .post(
                &format!("/databases/0/dimensions/{region}/elements"),
                json!({"items": [
                    {"name": "Total", "children": [{"element": "North"}, {"element": "South", "weight": 2}]},
                    {"name": "North"},
                    {"name": "South"},
                ]}),
            )
            .await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let r = self
            .post(
                &format!("/databases/0/dimensions/{month}/elements"),
                json!({"items": [{"name": "Jan"}, {"name": "Feb"}, {"name": "Q1", "children": [{"element": "Jan"}, {"element": "Feb"}]}]}),
            )
            .await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let cube = self.post("/databases/0/cubes", json!({"name": "Revenue", "dimensions": ["Region", "Month"]})).await;
        assert_eq!(cube.status(), StatusCode::CREATED);
        (format!("/databases/0/dimensions/{region}"), format!("/databases/0/cubes/{}", cube.json::<Value>().await.unwrap()["id"]))
    }
}

async fn problem(r: Response) -> Value {
    assert_eq!(r.headers()["content-type"], "application/problem+json");
    r.json().await.unwrap()
}

#[tokio::test]
async fn database_crud_follows_rest_conventions() {
    let api = Api::spawn().await;

    let r = api.post("/databases", json!({"name": "Sales"})).await;
    assert_eq!(r.status(), StatusCode::CREATED);
    assert_eq!(r.headers()["location"], "/api/v1/databases/0");
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"id": 0, "name": "Sales", "type": "normal"}));

    let list: Value = api.get("/databases?name=Sales").await.json().await.unwrap();
    assert_eq!(list["total"], 1);

    let r = api.post("/databases", json!({"name": "Sales"})).await;
    assert_eq!(r.status(), StatusCode::CONFLICT);
    let p = problem(r).await;
    assert_eq!(p["code"], "database_name_in_use");
    assert_eq!(p["status"], 409);

    let r = api.patch("/databases/0", json!({"name": "Revenue"})).await;
    assert_eq!(r.json::<Value>().await.unwrap()["name"], "Revenue");

    assert_eq!(api.delete("/databases/0").await.status(), StatusCode::NO_CONTENT);
    let r = api.get("/databases/0").await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(problem(r).await["code"], "database_not_found");
}

#[tokio::test]
async fn malformed_requests_get_problem_details() {
    let api = Api::spawn().await;

    let r = api.client.post(format!("{}/databases", api.base)).header("content-type", "application/json").body("{").send().await.unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(problem(r).await["code"], "invalid_body");

    let r = api.post("/databases", json!({"name": "X", "colour": "red"})).await;
    assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(problem(r).await["code"], "invalid_body");

    let r = api.get("/databases/abc").await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(problem(r).await["code"], "invalid_path");

    let r = api.get("/nothing/here").await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(problem(r).await["code"], "route_not_found");
}

#[tokio::test]
async fn element_batches_resolve_names_within_the_batch_and_are_atomic() {
    let api = Api::spawn().await;
    let (region, _) = api.fixture().await;
    let elements = &format!("{region}/elements");

    let list: Value = api.get(elements).await.json().await.unwrap();
    assert_eq!(list["total"], 3);
    let total = &list["items"][0];
    assert_eq!(total["name"], "Total");
    assert_eq!(total["type"], "consolidated");
    assert_eq!(total["children"], json!([{"id": 1, "weight": 1.0}, {"id": 2, "weight": 2.0}]));

    // One bad item (a cycle) rejects the whole batch, naming its index.
    let r = api.post(elements, json!({"items": [{"name": "East"}, {"name": "North2", "children": [{"element": "Total"}]}, {"name": "Loop", "children": [{"element": "Loop"}]}]})).await;
    assert_eq!(r.status(), StatusCode::CONFLICT);
    let p = problem(r).await;
    assert_eq!(p["index"], 2);
    assert_eq!((&p["code"], &p["error_code"], &p["detail"]), (&json!("circular_reference"), &json!(4001), &json!("cycle detected in the element hierarchy")));
    assert_eq!(api.get(elements).await.json::<Value>().await.unwrap()["total"], 3, "nothing from the failed batch was kept");

    // PUT upserts by name: re-sending is idempotent, children get replaced.
    let batch = json!({"items": [{"name": "North"}, {"name": "West"}, {"name": "Total", "children": [{"element": "North"}, {"element": "West"}]}]});
    assert_eq!(api.put(elements, batch.clone()).await.status(), StatusCode::OK);
    let again: Value = api.put(elements, batch).await.json().await.unwrap();
    assert_eq!(again["items"][2]["children"], json!([{"id": 1, "weight": 1.0}, {"id": 3, "weight": 1.0}]));
    assert_eq!(api.get(elements).await.json::<Value>().await.unwrap()["total"], 4);

    // PATCH batch: rename, move, retype.
    let r = api.patch(elements, json!({"items": [{"element": "West", "name": "Westen", "position": 0}, {"element": 2, "type": "string"}]})).await;
    assert_eq!(r.status(), StatusCode::OK);
    let items: Value = api.get(&format!("{elements}?limit=1")).await.json().await.unwrap();
    assert_eq!(items["items"][0]["name"], "Westen");
    assert_eq!(api.get(&format!("{elements}/2")).await.json::<Value>().await.unwrap()["type"], "string");

    // Batch delete by id or name; an unknown one deletes nothing.
    let r = api.post(&format!("{elements}/delete"), json!({"items": [2, "Nope"]})).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(problem(r).await["index"], 1);
    assert_eq!(api.post(&format!("{elements}/delete"), json!({"items": [2, "Westen"]})).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(api.get(elements).await.json::<Value>().await.unwrap()["total"], 2);

    assert_eq!(api.delete(elements).await.status(), StatusCode::UNPROCESSABLE_ENTITY, "clearing needs all=true");
    assert_eq!(api.delete(&format!("{elements}?all=true")).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(api.get(elements).await.json::<Value>().await.unwrap()["total"], 0);
}

#[tokio::test]
async fn cell_batches_write_leaves_and_splash_and_read_back() {
    let api = Api::spawn().await;
    let (_, cube) = api.fixture().await;
    let cells = format!("{cube}/cells");
    assert_eq!(api.get(&cube).await.json::<Value>().await.unwrap()["modified"], Value::Null, "nothing written yet");
    let before = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();

    let r = api
        .put(
            &cells,
            json!({"items": [
                {"path": ["North", "Jan"], "value": 10},
                {"path": ["South", "Jan"], "value": 5},
                {"path": ["North", "Feb"], "value": "note"},
                {"path": ["Total", "Q1"], "value": null},
                {"path": ["North", "Jan"], "value": 3},
                {"path": ["Total", "Feb"], "value": 30},
            ]}),
        )
        .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert!(api.get(&cube).await.json::<Value>().await.unwrap()["modified"].as_u64().unwrap() >= before, "a write sets the cube's modification time");

    let q: Value = api.post(&format!("{cells}/query"), json!({"area": [["North", "South", "Total"], ["Jan"]]})).await.json().await.unwrap();
    assert_eq!(q["items"], json!([{"path": [1, 0], "value": 3.0}, {"path": [2, 0], "value": null}, {"path": [0, 0], "value": 3.0}]));

    // An empty Total/Feb splashed 30 over North (weight 1) + South (weight 2): 10 each.
    let one: Value = api.get(&format!("{cells}/Total,Feb")).await.json().await.unwrap();
    assert_eq!(one, json!({"path": [0, 1], "value": 30.0}));
    assert_eq!(api.get(&format!("{cells}/2,1")).await.json::<Value>().await.unwrap()["value"], 10.0);

    let r: Value = api.put(&format!("{cells}/1,1"), json!({"value": 7})).await.json().await.unwrap();
    assert_eq!(r["value"], 7.0);

    // Export pages through stored base cells.
    let page: Value = api.get(&format!("{cells}?limit=2")).await.json().await.unwrap();
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    assert_eq!(page["next_offset"], 2);
    let rest: Value = api.get(&format!("{cells}?offset=2")).await.json().await.unwrap();
    assert_eq!(rest["items"].as_array().unwrap().len(), 1);
    assert!(rest.get("next_offset").is_none());

    // A string can't splash; the failing item's index is reported.
    let r = api.put(&cells, json!({"items": [{"path": [1, 1], "value": 1}, {"path": ["Total", "Q1"], "value": "x"}]})).await;
    assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(problem(r).await["index"], 1);

    let r = api.get(&format!("{cells}/1")).await;
    assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(problem(r).await["code"], "invalid_coordinates");
}

#[tokio::test]
async fn deleting_an_element_clears_its_cells_and_dimensions_in_use_are_protected() {
    let api = Api::spawn().await;
    let (region, cube) = api.fixture().await;
    api.put(&format!("{cube}/cells"), json!({"items": [{"path": [1, 1], "value": 4}, {"path": [2, 1], "value": 6}]})).await;

    assert_eq!(api.delete(&format!("{region}/elements/1")).await.status(), StatusCode::NO_CONTENT);
    let cube_dto: Value = api.get(&cube).await.json().await.unwrap();
    assert_eq!(cube_dto["cell_count"], 1);
    let page: Value = api.get(&format!("{cube}/cells")).await.json().await.unwrap();
    assert_eq!(page["items"], json!([{"path": [2, 1], "value": 6.0}]));

    let r = api.delete(&region).await;
    assert_eq!(r.status(), StatusCode::CONFLICT);
    assert_eq!(problem(r).await["code"], "dimension_in_use");

    assert_eq!(api.delete(&cube).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(api.delete(&region).await.status(), StatusCode::NO_CONTENT);
    let attr: Value = api.get("/databases/0/dimensions?type=attribute").await.json().await.unwrap();
    let names: Vec<&str> = attr["items"].as_array().unwrap().iter().map(|d| d["name"].as_str().unwrap()).collect();
    assert!(!names.contains(&"#_Region_"), "attribute backing went with the dimension: {names:?}");
}

#[tokio::test]
async fn what_the_engine_provisions_is_not_deleted_or_renamed_on_its_own() {
    let api = Api::spawn().await;
    let (region, cube) = api.fixture().await;
    let id_of = |kind: &'static str, name: &'static str| {
        let api = &api;
        async move {
            let list: Value = api.get(&format!("/databases/0/{kind}")).await.json().await.unwrap();
            let id = list["items"].as_array().unwrap().iter().find(|i| i["name"] == name).unwrap_or_else(|| panic!("no {name}"))["id"].clone();
            format!("/databases/0/{kind}/{id}")
        }
    };
    let cubes = [id_of("cubes", "#_Region_").await, id_of("cubes", "#_#_DIMENSION__").await];
    let dimensions = [id_of("dimensions", "#_DIMENSION_").await, id_of("dimensions", "#_Region_").await, id_of("dimensions", "#_#_DIMENSION__").await];
    for (paths, delete, rename) in [(&cubes[..], "cube_undeletable", "cube_unrenamable"), (&dimensions[..], "dimension_undeletable", "dimension_unrenamable")] {
        for path in paths {
            let r = api.delete(path).await;
            assert_eq!(r.status(), StatusCode::CONFLICT, "{path}");
            assert_eq!(problem(r).await["code"], delete);
            let r = api.patch(path, json!({"name": "Mine"})).await;
            assert_eq!(r.status(), StatusCode::CONFLICT, "{path}");
            assert_eq!(problem(r).await["code"], rename);
            assert_eq!(api.get(path).await.status(), StatusCode::OK);
        }
    }

    // A client's own cube and dimension of these types are not the engine's.
    let own = api.post("/databases/0/dimensions", json!({"name": "Own", "type": "attribute"})).await.json::<Value>().await.unwrap()["id"].clone();
    for cube_type in ["attribute", "system"] {
        let r = api.post("/databases/0/cubes", json!({"name": "Own", "type": cube_type, "dimensions": ["Own", "Region"]})).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let id = r.json::<Value>().await.unwrap()["id"].clone();
        assert_eq!(api.delete(&format!("/databases/0/cubes/{id}")).await.status(), StatusCode::NO_CONTENT);
    }
    assert_eq!(api.delete(&format!("/databases/0/dimensions/{own}")).await.status(), StatusCode::NO_CONTENT);

    // With their dimension they are renamed and deleted.
    assert_eq!(api.patch(&region, json!({"name": "Area"})).await.status(), StatusCode::OK);
    assert_eq!(api.get(&cubes[0]).await.json::<Value>().await.unwrap()["name"], "#_Area_");
    assert_eq!(api.delete(&cubes[0]).await.status(), StatusCode::CONFLICT);
    assert_eq!(api.delete(&cube).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(api.delete(&region).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(api.get(&cubes[0]).await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_cube_with_a_dimension_given_twice_is_refused() {
    let api = Api::spawn().await;
    api.fixture().await;
    let r = api.post("/databases/0/cubes", json!({"name": "Twice", "dimensions": ["Region", "Month", "Region"]})).await;
    assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(problem(r).await["detail"].as_str().unwrap().contains("only once"));
    assert_eq!(api.get("/databases/0/cubes?name=Twice").await.json::<Value>().await.unwrap()["total"], 0);
}

#[tokio::test]
async fn locks_journal_writes_for_rollback() {
    let api = Api::spawn().await;
    let (_, cube) = api.fixture().await;
    api.put(&format!("{cube}/cells/1,1"), json!({"value": 10})).await;

    let r = api.post(&format!("{cube}/locks"), json!({"area": [["North"], ["Jan", "Feb"]]})).await;
    assert_eq!(r.status(), StatusCode::CREATED);
    let location = r.headers()["location"].to_str().unwrap().to_string();
    let lock: Value = r.json().await.unwrap();

    let r = api.post(&format!("{cube}/locks"), json!({"area": [["Total"], ["Jan"]]})).await;
    assert_eq!(r.status(), StatusCode::CONFLICT, "overlaps the first lock");

    api.put(&format!("{cube}/cells/1,1"), json!({"value": 99})).await;
    let lock_path = location.trim_start_matches("/api/v1");
    assert_eq!(api.get(lock_path).await.json::<Value>().await.unwrap()["steps"], 1);

    assert_eq!(api.post(&format!("{lock_path}/rollback"), json!(null)).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(api.get(&format!("{cube}/cells/1,1")).await.json::<Value>().await.unwrap()["value"], 10.0);
    assert_eq!(api.get(&format!("{cube}/locks/{}", lock["id"])).await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn openapi_spec_describes_every_route() {
    let api = Api::spawn().await;
    let spec: Value = api.get("/openapi.json").await.json().await.unwrap();
    let paths = spec["paths"].as_object().unwrap();
    assert_eq!(paths.len(), 27, "the docs routes aren't part of the API spec");
    assert!(paths["/api/v1/databases/{db}/cubes/{cube}/cells/export"].as_object().unwrap().contains_key("post"), "the streamed export is described");
    let element_ops = paths["/api/v1/databases/{db}/dimensions/{dim}/elements"].as_object().unwrap();
    for method in ["get", "post", "put", "patch", "delete"] {
        assert!(element_ops.contains_key(method), "missing {method}");
    }
    // Query parameters must be documented as query, not path, parameters.
    let params = element_ops["get"]["parameters"].as_array().unwrap();
    let limit = params.iter().find(|p| p["name"] == "limit").unwrap();
    assert_eq!(limit["in"], "query");
    let page = api.get("/docs").await.text().await.unwrap();
    assert!(page.contains("swagger-ui"));
    assert!(!page.contains("https://"), "the docs page loads nothing from the internet");
}

#[tokio::test]
async fn swagger_ui_assets_are_served_from_the_binary() {
    let api = Api::spawn().await;
    let base = format!("/docs/{}", fluxolap_api::SWAGGER_UI_VERSION);
    let js = api.get(&format!("{base}/swagger-ui-bundle.js")).await;
    assert_eq!(js.status(), StatusCode::OK);
    assert!(js.headers()["content-type"].to_str().unwrap().starts_with("text/javascript"));
    assert!(js.headers()["cache-control"].to_str().unwrap().contains("immutable"));
    assert!(js.text().await.unwrap().contains("SwaggerUIBundle"));
    assert_eq!(api.get(&format!("{base}/swagger-ui.css")).await.status(), StatusCode::OK);
    assert!(api.get(&format!("{base}/LICENSE")).await.text().await.unwrap().contains("Apache License"));
    assert!(api.get(&format!("{base}/NOTICE")).await.text().await.unwrap().contains("SmartBear"));
    assert_eq!(api.get(&format!("{base}/nope.js")).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(api.get("/docs/1.0.0/swagger-ui.css").await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_database_exports_and_imports_as_a_file() {
    let api = Api::spawn().await;
    let (_, cube) = api.fixture().await;
    api.put(&format!("{cube}/cells"), json!({"items": [{"path": ["North", "Jan"], "value": 4}, {"path": ["South", "Feb"], "value": "note"}]})).await;

    let r = api.get("/databases/0/export").await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["content-type"], "application/octet-stream");
    assert_eq!(r.headers()["content-disposition"], "attachment; filename=\"Sales.bin.zst\"");
    let file = r.bytes().await.unwrap();

    // Importing while "Sales" exists is a conflict.
    let upload = |bytes: Vec<u8>| api.client.post(format!("{}/databases/import", api.base)).header("content-type", "application/octet-stream").body(bytes).send();
    let r = upload(file.to_vec()).await.unwrap();
    assert_eq!(r.status(), StatusCode::CONFLICT);
    assert_eq!(problem(r).await["code"], "database_name_in_use");

    assert_eq!(api.delete("/databases/0").await.status(), StatusCode::NO_CONTENT);
    // A damaged file is refused, and leaves no database behind.
    let r = upload(file[..file.len() / 2].to_vec()).await.unwrap();
    assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(problem(r).await["detail"].as_str().unwrap().contains("database file"));
    assert_eq!(api.get("/databases").await.json::<Value>().await.unwrap()["total"], 0);

    let r = upload(file.to_vec()).await.unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let location = r.headers()["location"].to_str().unwrap().trim_start_matches("/api/v1").to_string();
    let db: Value = r.json().await.unwrap();
    assert_eq!(db["name"], "Sales");

    let cubes: Value = api.get(&format!("{location}/cubes?name=Revenue")).await.json().await.unwrap();
    let cube = format!("{location}/cubes/{}", cubes["items"][0]["id"]);
    let q: Value = api.post(&format!("{cube}/cells/query"), json!({"paths": [["North", "Jan"], ["South", "Feb"], ["Total", "Jan"]]})).await.json().await.unwrap();
    let values: Vec<&Value> = q["items"].as_array().unwrap().iter().map(|c| &c["value"]).collect();
    assert_eq!(values, [&json!(4.0), &json!("note"), &json!(4.0)]);

    let r = upload(b"definitely not a database".to_vec()).await.unwrap();
    assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(problem(r).await["code"], "invalid_database_file");
}

async fn spawn_with(options: fluxolap_api::Options) -> String {
    let app = fluxolap_api::router_with(fluxolap_engine::AppState::new(), options);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn preflight(server: &str, origin: &str) -> reqwest::Response {
    Client::new()
        .request(reqwest::Method::OPTIONS, format!("{server}/api/v1/databases"))
        .header("origin", origin)
        .header("access-control-request-method", "POST")
        .header("access-control-request-headers", "content-type")
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn cors_is_off_by_default_and_allows_configured_origins() {
    let plain = spawn_with(Default::default()).await;
    assert!(preflight(&plain, "http://localhost:8080").await.headers().get("access-control-allow-origin").is_none());

    let server = spawn_with(fluxolap_api::Options { cors: fluxolap_api::Cors::parse("http://localhost:8080, https://olap.example.com/"), ..Default::default() }).await;
    let r = preflight(&server, "https://olap.example.com").await;
    assert_eq!(r.headers()["access-control-allow-origin"], "https://olap.example.com");
    assert!(preflight(&server, "https://evil.example.com").await.headers().get("access-control-allow-origin").is_none());
    let r = Client::new().get(format!("{server}/api/v1/databases")).header("origin", "http://localhost:8080").send().await.unwrap();
    assert_eq!(r.headers()["access-control-allow-origin"], "http://localhost:8080");
    assert!(r.headers()["access-control-expose-headers"].to_str().unwrap().to_lowercase().contains("location"));

    let any = spawn_with(fluxolap_api::Options { cors: fluxolap_api::Cors::parse("*"), ..Default::default() }).await;
    assert_eq!(preflight(&any, "https://anywhere.example").await.headers()["access-control-allow-origin"], "*");
}

#[tokio::test]
async fn a_web_app_directory_is_served_at_ui() {
    let dir = std::env::temp_dir().join(format!("fluxolap-ui-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("assets")).unwrap();
    std::fs::write(dir.join("index.html"), "<html>fluxoscope</html>").unwrap();
    std::fs::write(dir.join("assets/app.css"), "body{}").unwrap();
    let server = spawn_with(fluxolap_api::Options { ui_dir: Some(dir.clone()), ..Default::default() }).await;
    let client = Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();

    assert_eq!(client.get(format!("{server}/")).send().await.unwrap().headers()["location"], "/ui/");
    assert_eq!(client.get(format!("{server}/ui")).send().await.unwrap().headers()["location"], "/ui/");
    assert_eq!(client.get(format!("{server}/ui/")).send().await.unwrap().text().await.unwrap(), "<html>fluxoscope</html>");
    assert_eq!(client.get(format!("{server}/ui/assets/app.css")).send().await.unwrap().text().await.unwrap(), "body{}");
    assert_eq!(client.get(format!("{server}/api/v1")).send().await.unwrap().status(), StatusCode::OK, "the API still works");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn element_lists_can_be_limited_to_top_level_elements() {
    let api = Api::spawn().await;
    let (region, _) = api.fixture().await;
    let roots: Value = api.get(&format!("{region}/elements?roots=true")).await.json().await.unwrap();
    let names: Vec<&str> = roots["items"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["Total"]);
}

#[tokio::test]
async fn example_files_are_listed_and_imported_by_name() {
    // An example file: the fixture database, exported.
    let source = Api::spawn().await;
    source.fixture().await;
    let bytes = source.get("/databases/0/export").await.bytes().await.unwrap();
    let dir = std::env::temp_dir().join(format!("fluxolap-examples-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("db-7-Sales.bin.zst"), &bytes).unwrap();
    std::fs::write(dir.join("registry.bin.zst"), &bytes).unwrap();
    std::fs::write(dir.join("junk.bin.zst"), b"not a database").unwrap();
    std::fs::write(dir.join("notes.txt"), b"hello").unwrap();

    let server = spawn_with(fluxolap_api::Options { examples_dirs: vec![dir.join("missing"), dir.clone()], ..Default::default() }).await;
    let client = Client::new();
    let list = || async { client.get(format!("{server}/api/v1/examples")).send().await.unwrap().json::<Value>().await.unwrap() };
    let import = |file: &str| client.post(format!("{server}/api/v1/examples/{file}/import")).send();

    let examples = list().await;
    assert_eq!(examples["total"], 1, "only real database files, not the registry: {examples}");
    assert_eq!(examples["items"][0], json!({"file": "db-7-Sales.bin.zst", "name": "Sales", "size": bytes.len(), "loaded": false}));

    let r = import("db-7-Sales.bin.zst").await.unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    assert_eq!(r.json::<Value>().await.unwrap()["name"], "Sales");
    assert_eq!(list().await["items"][0]["loaded"], true);
    assert_eq!(import("db-7-Sales.bin.zst").await.unwrap().status(), StatusCode::CONFLICT);

    for file in ["notes.txt", "registry.bin.zst", "..%2Fdb-7-Sales.bin.zst", "nope.bin.zst"] {
        let r = import(file).await.unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{file}");
        assert_eq!(r.json::<Value>().await.unwrap()["code"], "example_not_found");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn stats_report_memory_contents_and_requests() {
    let api = Api::spawn().await;
    let (_, cube) = api.fixture().await;
    api.put(&format!("{cube}/cells"), json!({"items": [{"path": ["North", "Jan"], "value": 4}, {"path": ["South", "Feb"], "value": "note"}]})).await;
    api.post(&format!("{cube}/locks"), json!({"area": [["North"], ["Jan"]]})).await;
    assert_eq!(api.get("/no/such/route").await.status(), StatusCode::NOT_FOUND);

    let stats: Value = api.get("/stats").await.json().await.unwrap();
    assert_eq!(stats["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(stats["pid"], std::process::id());
    assert_eq!(stats["totals"]["databases"], 1);
    assert_eq!(stats["totals"]["cells"], 2);
    let db = &stats["databases"][0];
    assert_eq!((db["name"].as_str(), db["loaded"].as_bool(), db["cells"].as_u64()), (Some("Sales"), Some(true), Some(2)));
    let revenue = db["cubes"].as_array().unwrap().iter().find(|c| c["name"] == "Revenue").unwrap();
    assert_eq!((revenue["type"].as_str(), revenue["dimensions"].as_u64(), revenue["cells"].as_u64()), (Some("normal"), Some(2), Some(2)));
    assert_eq!((revenue["hot_cells"].as_u64(), revenue["locks"].as_u64()), (Some(2), Some(1)));
    assert!(revenue["hot_bytes"].as_u64().unwrap() > 0);
    assert_eq!(stats["memory"]["data_bytes"], db["bytes"]);
    if cfg!(target_os = "linux") {
        assert!(stats["memory"]["rss_bytes"].as_u64().unwrap() > 1024 * 1024, "{}", stats["memory"]);
        assert!(stats["memory"]["system_total_bytes"].as_u64().is_some());
    }

    let requests = &stats["requests"];
    assert_eq!(requests["total"], 9, "6 in the fixture, the cell write, the lock and the unknown route: {requests}");
    assert_eq!(requests["client_errors"], 1, "the unknown route");
    assert_eq!(requests["in_flight"], 0);
    let again: Value = api.get("/stats").await.json().await.unwrap();
    assert_eq!(again["requests"]["total"], requests["total"], "reading the stats isn't counted");
}

#[tokio::test]
async fn a_dimension_reports_when_it_last_changed() {
    let api = Api::spawn().await;
    let before = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let (region, _) = api.fixture().await;
    let modified = api.get(&region).await.json::<Value>().await.unwrap()["modified"].as_u64().expect("a dimension's modification time");
    assert!(modified >= before, "creating the dimension and its elements sets it");
}

#[tokio::test]
async fn skip_empty_leaves_out_cells_without_a_value() {
    let api = Api::spawn().await;
    let (_, cube) = api.fixture().await;
    api.put(&format!("{cube}/cells"), json!({"items": [{"path": ["North", "Jan"], "value": 4}]})).await;
    let area = json!([["Total", "North", "South"], ["Jan", "Feb", "Q1"]]);
    let all: Value = api.post(&format!("{cube}/cells/query"), json!({"area": area})).await.json().await.unwrap();
    assert_eq!(all["total"], 9);
    let sparse: Value = api.post(&format!("{cube}/cells/query"), json!({"area": area, "skip_empty": true})).await.json().await.unwrap();
    // North/Jan, and the totals it rolls into: Total/Jan, North/Q1, Total/Q1.
    let paths: Vec<&Value> = sparse["items"].as_array().unwrap().iter().map(|c| &c["path"]).collect();
    assert_eq!(paths, [&json!([0, 0]), &json!([0, 2]), &json!([1, 0]), &json!([1, 2])]);
    assert_eq!(sparse["total"], 4);
}

/// The lines of a streamed export: the cells, and the number on its closing `{"total": n}` line, which must be its last.
async fn stream(api: &Api, cube: &str, body: Value) -> (Vec<Value>, u64) {
    let r = api.post(&format!("{cube}/cells/export"), body).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["content-type"], "application/x-ndjson");
    let text = r.text().await.unwrap();
    let mut lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let last = lines.pop().expect("a total line");
    let total = last["total"].as_u64().expect("the last line is the total");
    assert_eq!(total as usize, lines.len());
    (lines, total)
}

#[tokio::test]
async fn an_export_streams_the_stored_cells_of_an_area() {
    let api = Api::spawn().await;
    let (_, cube) = api.fixture().await;
    let r = api.put(&format!("{cube}/cells"), json!({"items": [{"path": ["North", "Jan"], "value": 4}, {"path": ["South", "Feb"], "value": 6.5}]})).await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    // Element ids: Total 0, North 1, South 2; Jan 0, Feb 1, Q1 2. One line per cell: the ids, then the value.
    let (mut all, _) = stream(&api, &cube, json!({})).await;
    all.sort_by_key(|c| c.to_string());
    assert_eq!(all, [json!([1, 0, 4.0]), json!([2, 1, 6.5])]);
    // A consolidated element stands for its base elements; nothing aggregates.
    let (cells, _) = stream(&api, &cube, json!({"area": [["Total"], ["Jan"]]})).await;
    assert_eq!(cells, [json!([1, 0, 4.0])]);
    // An empty list: every base element of the dimension.
    let (cells, _) = stream(&api, &cube, json!({"area": [[], ["Feb"]]})).await;
    assert_eq!(cells, [json!([2, 1, 6.5])]);
    let (_, total) = stream(&api, &cube, json!({"type": "string"})).await;
    assert_eq!(total, 0);
    // Errors come before the stream, as problem details.
    let p = problem(api.post(&format!("{cube}/cells/export"), json!({"area": [["Total"]]})).await).await;
    assert_eq!(p["status"], 422);
    assert_eq!(api.post("/databases/0/cubes/99/cells/export", json!({})).await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_export_larger_than_a_chunk_arrives_whole() {
    let api = Api::spawn().await;
    assert_eq!(api.post("/databases", json!({"name": "Big"})).await.status(), StatusCode::CREATED);
    let mut dims = Vec::new();
    for (name, n) in [("A", 400), ("B", 300)] {
        let id = api.post("/databases/0/dimensions", json!({"name": name})).await.json::<Value>().await.unwrap()["id"].clone();
        let items: Vec<Value> = (0..n).map(|i| json!({"name": format!("{name}{i}")})).collect();
        assert_eq!(api.post(&format!("/databases/0/dimensions/{id}/elements"), json!({"items": items})).await.status(), StatusCode::CREATED);
        dims.push(name);
    }
    let cube = api.post("/databases/0/cubes", json!({"name": "C", "dimensions": dims})).await.json::<Value>().await.unwrap()["id"].clone();
    let cube = format!("/databases/0/cubes/{cube}");
    // 120,000 cells, a few MB of lines: several chunks.
    let items: Vec<Value> = (0..400).flat_map(|a| (0..300).map(move |b| json!({"path": [format!("A{a}"), format!("B{b}")], "value": a * 1000 + b + 1}))).collect();
    assert_eq!(api.put(&format!("{cube}/cells"), json!({"items": items})).await.status(), StatusCode::NO_CONTENT);
    let (cells, total) = stream(&api, &cube, json!({})).await;
    assert_eq!(total, 120_000);
    let sum: f64 = cells.iter().map(|c| c[2].as_f64().unwrap()).sum();
    assert_eq!(sum, (0..400).flat_map(|a| (0..300).map(move |b| (a * 1000 + b + 1) as f64)).sum::<f64>());
}

#[tokio::test]
async fn add_mode_adds_to_base_cells_and_refuses_the_rest() {
    let api = Api::spawn().await;
    let (_, cube) = api.fixture().await;
    let cells = format!("{cube}/cells");
    assert_eq!(api.put(&cells, json!({"items": [{"path": ["North", "Jan"], "value": 4}]})).await.status(), StatusCode::NO_CONTENT);
    let add = json!({"mode": "add", "items": [{"path": ["North", "Jan"], "value": 3}, {"path": ["South", "Feb"], "value": 2.5}, {"path": ["North", "Jan"], "value": null}]});
    assert_eq!(api.put(&cells, add).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(api.get(&format!("{cube}/cells/North,Jan")).await.json::<Value>().await.unwrap()["value"], 7.0);
    assert_eq!(api.get(&format!("{cube}/cells/South,Feb")).await.json::<Value>().await.unwrap()["value"], 2.5);
    // Checked before anything is written: a consolidated path, a string, `splash: false`.
    let p = problem(api.put(&cells, json!({"mode": "add", "items": [{"path": ["North", "Jan"], "value": 1}, {"path": ["Total", "Jan"], "value": 1}]})).await).await;
    assert_eq!((p["status"].as_u64(), p["index"].as_u64()), (Some(422), Some(1)));
    let p = problem(api.put(&cells, json!({"mode": "add", "items": [{"path": ["North", "Jan"], "value": "x"}]})).await).await;
    assert_eq!(p["status"], 422);
    let p = problem(api.put(&cells, json!({"mode": "add", "splash": false, "items": []})).await).await;
    assert_eq!(p["status"], 422);
    assert_eq!(api.get(&format!("{cube}/cells/North,Jan")).await.json::<Value>().await.unwrap()["value"], 7.0);
}

#[tokio::test]
async fn without_splash_a_value_is_stored_at_a_consolidated_coordinate() {
    let api = Api::spawn().await;
    let (_, cube) = api.fixture().await;
    let cells = format!("{cube}/cells");
    // Splashing refuses a string at a consolidated coordinate; stored as it is, it stays there and the base cells are untouched.
    assert_eq!(api.put(&cells, json!({"items": [{"path": ["Total", "Jan"], "value": "note"}]})).await.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(api.put(&cells, json!({"splash": false, "items": [{"path": ["Total", "Jan"], "value": "note"}]})).await.status(), StatusCode::NO_CONTENT);
    let (stored, _) = stream(&api, &cube, json!({})).await;
    assert_eq!(stored, [json!([0, 0, "note"])]);
}

#[tokio::test]
async fn clear_removes_the_stored_cells_of_an_area() {
    let api = Api::spawn().await;
    let (_, cube) = api.fixture().await;
    let items: Vec<Value> = ["North", "South"].iter().flat_map(|r| ["Jan", "Feb"].map(|m| json!({"path": [r, m], "value": 1}))).collect();
    assert_eq!(api.put(&format!("{cube}/cells"), json!({"items": items})).await.status(), StatusCode::NO_CONTENT);
    // Total covers North and South; Jan only.
    let r: Value = api.post(&format!("{cube}/cells/clear"), json!({"area": [["Total"], ["Jan"]]})).await.json().await.unwrap();
    assert_eq!(r["cleared"], 2);
    let (mut left, _) = stream(&api, &cube, json!({})).await;
    left.sort_by_key(|c| c.to_string());
    assert_eq!(left, [json!([1, 1, 1.0]), json!([2, 1, 1.0])]);
    // An empty list is the whole dimension; no area, the whole cube.
    let r: Value = api.post(&format!("{cube}/cells/clear"), json!({"area": [["North"], []]})).await.json().await.unwrap();
    assert_eq!(r["cleared"], 1);
    let r: Value = api.post(&format!("{cube}/cells/clear"), json!({})).await.json().await.unwrap();
    assert_eq!(r["cleared"], 1);
}

#[tokio::test]
async fn save_writes_the_changes_to_disk() {
    let dir = std::env::temp_dir().join(format!("fluxolap-save-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let api = Api::spawn_state(fluxolap_engine::AppState::load_from_dir(&dir).unwrap()).await;
    let (_, cube) = api.fixture().await;
    assert_eq!(api.put(&format!("{cube}/cells"), json!({"items": [{"path": ["North", "Jan"], "value": 4}]})).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(api.post("/databases/0/save", json!({})).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(api.post("/databases/99/save", json!({})).await.status(), StatusCode::NOT_FOUND);
    // A second server on the same directory sees the cell: it is on disk, not only in the first one's memory.
    let reader = Api::spawn_state(fluxolap_engine::AppState::load_from_dir(&dir).unwrap()).await;
    assert_eq!(reader.get(&format!("{cube}/cells/North,Jan")).await.json::<Value>().await.unwrap()["value"], 4.0);
    assert_eq!(api.put(&format!("{cube}/cells"), json!({"items": [{"path": ["South", "Jan"], "value": 5}]})).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(api.post("/save", json!({})).await.status(), StatusCode::NO_CONTENT);
    let reader = Api::spawn_state(fluxolap_engine::AppState::load_from_dir(&dir).unwrap()).await;
    assert_eq!(reader.get(&format!("{cube}/cells/South,Jan")).await.json::<Value>().await.unwrap()["value"], 5.0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The body of a request that has to succeed.
async fn ok(r: Response) -> Value {
    assert!(r.status().is_success(), "{} {}", r.status(), r.text().await.unwrap());
    let text = r.text().await.unwrap();
    if text.is_empty() { Value::Null } else { serde_json::from_str(&text).unwrap() }
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("fluxolap_api_{name}_{}", std::process::id()))
}

/// The sum of all numbers stored in a data directory's only database.
fn stored_sum(state: &fluxolap_engine::AppState) -> f64 {
    let databases = state.databases.read().unwrap();
    let id = databases.list_ids().next().unwrap();
    let loaded = state.resolve_loaded(&databases, id).unwrap();
    let cubes = loaded.cubes.read().unwrap();
    let number = |v: &fluxolap_storage::CellValue| if let fluxolap_storage::CellValue::Numeric(n) = v { *n } else { 0.0 };
    cubes.iter().map(|(id, _)| loaded.storage.iter_cube(id).iter().map(|(_, v)| number(v)).sum::<f64>()).sum()
}

/// The dirty mark was set before the cells were added: a save in between took it, and no later save wrote the rest.
#[tokio::test(flavor = "multi_thread")]
async fn cells_added_during_a_save_are_in_the_next_one() {
    let dir = temp_dir("add_during_save");
    let state = fluxolap_engine::AppState::load_from_dir(&dir).unwrap();
    let api = Api::spawn_state(state.clone()).await;
    let (dim, cube) = api.fixture().await;
    let items: Vec<Value> = (0..1000).map(|i| json!({"name": format!("e{i}")})).collect();
    ok(api.post(&format!("{dim}/elements"), json!({"items": items})).await).await;
    let cells: Vec<Value> = (0..100_000).map(|i| json!({"path": [3 + i % 1000, i % 2], "value": 1})).collect();
    let (url, client, body) = (format!("{}{cube}/cells", api.base), api.client.clone(), json!({"mode": "add", "items": cells}));
    let write = tokio::spawn(async move { client.put(url).json(&body).send().await.unwrap().status() });
    while !write.is_finished() {
        ok(api.send(reqwest::Method::POST, "/save", None).await).await;
    }
    assert_eq!(write.await.unwrap(), StatusCode::NO_CONTENT);
    ok(api.send(reqwest::Method::POST, "/save", None).await).await;
    assert_eq!(stored_sum(&state), 100_000.0);
    assert_eq!(stored_sum(&fluxolap_engine::AppState::load_from_dir(&dir).unwrap()), 100_000.0);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_rollback_does_not_bring_back_cells_of_deleted_elements() {
    let api = Api::spawn().await;
    let (dim, cube) = api.fixture().await;
    let write = |value: i32| json!({"items": [{"path": ["North", "Jan"], "value": value}, {"path": ["South", "Jan"], "value": value}]});
    ok(api.put(&format!("{cube}/cells"), write(5)).await).await;
    ok(api.post(&format!("{cube}/locks"), json!({"area": [["Total"], ["Q1"]]})).await).await;
    ok(api.put(&format!("{cube}/cells"), write(6)).await).await;
    ok(api.delete(&format!("{dim}/elements/1")).await).await;
    ok(api.send(reqwest::Method::POST, &format!("{cube}/locks/0/rollback"), None).await).await;
    assert_eq!(ok(api.get(&cube).await).await["cell_count"], 1);
    assert_eq!(ok(api.get(&format!("{cube}/cells")).await).await["items"], json!([{"path": [2, 0], "value": 5.0}]));

    // The same when the dimension loses all its elements.
    ok(api.post(&format!("{cube}/locks"), json!({"area": [["Total"], ["Q1"]]})).await).await;
    ok(api.put(&format!("{cube}/cells"), json!({"items": [{"path": ["South", "Jan"], "value": 9}]})).await).await;
    ok(api.delete(&format!("{dim}/elements?all=true")).await).await;
    ok(api.send(reqwest::Method::POST, &format!("{cube}/locks/1/rollback"), None).await).await;
    assert_eq!(ok(api.get(&cube).await).await["cell_count"], 0);
}

#[tokio::test]
async fn clearing_a_cube_under_an_area_lock_can_be_rolled_back() {
    let api = Api::spawn().await;
    let (_, cube) = api.fixture().await;
    ok(api.put(&format!("{cube}/cells"), json!({"items": [{"path": ["North", "Jan"], "value": 5}]})).await).await;
    ok(api.post(&format!("{cube}/locks"), json!({"area": [["Total"], ["Q1"]]})).await).await;
    ok(api.delete(&format!("{cube}/cells")).await).await;
    assert_eq!(ok(api.get(&cube).await).await["cell_count"], 0);
    assert_eq!(ok(api.get(&format!("{cube}/locks")).await).await["items"][0]["steps"], 1);
    ok(api.send(reqwest::Method::POST, &format!("{cube}/locks/0/rollback"), None).await).await;
    assert_eq!(ok(api.get(&format!("{cube}/cells")).await).await["items"], json!([{"path": [1, 0], "value": 5.0}]));
}

/// A name taken for the attribute cube used to leave the dimension created, or renamed, without it.
#[tokio::test]
async fn a_refused_dimension_create_or_rename_changes_nothing() {
    let api = Api::spawn().await;
    let (dim, _) = api.fixture().await;
    for name in ["#_Product_", "#_Area_"] {
        ok(api.post("/databases/0/cubes", json!({"name": name, "dimensions": ["Region"]})).await).await;
    }
    let before = ok(api.get("/databases/0/dimensions").await).await;
    let r = api.post("/databases/0/dimensions", json!({"name": "Product"})).await;
    assert_eq!(r.status(), StatusCode::CONFLICT);
    assert_eq!(problem(r).await["code"], "cube_name_in_use");
    assert_eq!(api.patch(&dim, json!({"name": "Area"})).await.status(), StatusCode::CONFLICT);
    let r = api.patch(&dim, json!({"name": "Month"})).await;
    assert_eq!(problem(r).await["code"], "dimension_name_in_use");
    assert_eq!(ok(api.get("/databases/0/dimensions").await).await, before);
    ok(api.patch(&dim, json!({"name": "Land"})).await).await;
}

#[tokio::test]
async fn a_base_element_given_children_loses_its_cells_but_not_its_attributes() {
    let api = Api::spawn().await;
    let (dim, cube) = api.fixture().await;
    let (attributes, attribute_cube) = region_attributes(&api).await;
    ok(api.post(&format!("{attributes}/elements"), json!({"items": [{"name": "Label", "type": "string"}]})).await).await;
    ok(api.put(&format!("{attribute_cube}/cells"), json!({"items": [{"path": ["Label", "North"], "value": "N"}]})).await).await;
    let write = json!({"items": [{"path": ["North", "Jan"], "value": 5}, {"path": ["South", "Jan"], "value": 7}]});
    ok(api.put(&format!("{cube}/cells"), write).await).await;

    ok(api.post(&format!("{dim}/elements"), json!({"items": [{"name": "Oslo"}]})).await).await;
    assert_eq!(ok(api.get(&cube).await).await["cell_count"], 2, "adding elements removes nothing");
    ok(api.patch(&format!("{dim}/elements/1"), json!({"children": [{"element": "Oslo"}]})).await).await;
    assert_eq!(ok(api.get(&format!("{cube}/cells")).await).await["items"], json!([{"path": [2, 0], "value": 7.0}]));
    assert_eq!(ok(api.get(&attribute_cube).await).await["cell_count"], 1);
}

/// The attribute dimension and cube of `Region`, as URL paths.
async fn region_attributes(api: &Api) -> (String, String) {
    let dims = ok(api.get("/databases/0/dimensions?name=%23_Region_").await).await;
    let cubes = ok(api.get("/databases/0/cubes?name=%23_Region_").await).await;
    (format!("/databases/0/dimensions/{}", dims["items"][0]["id"]), format!("/databases/0/cubes/{}", cubes["items"][0]["id"]))
}

#[tokio::test]
async fn attributes_of_consolidated_elements_are_read_with_consolidate_false() {
    let api = Api::spawn().await;
    api.fixture().await;
    let (attributes, cube) = region_attributes(&api).await;
    ok(api.post(&format!("{attributes}/elements"), json!({"items": [{"name": "Label", "type": "string"}]})).await).await;
    let write = json!({"splash": false, "items": [{"path": ["Label", "Total"], "value": "All"}, {"path": ["Label", "North"], "value": "N"}]});
    ok(api.put(&format!("{cube}/cells"), write).await).await;

    let query = json!({"paths": [["Label", "Total"], ["Label", "North"], ["Label", "South"]], "consolidate": false});
    let cells = ok(api.post(&format!("{cube}/cells/query"), query).await).await;
    assert_eq!(cells["items"], json!([{"path": [0, 0], "value": "All"}, {"path": [0, 1], "value": "N"}, {"path": [0, 2], "value": null}]));
    for (area, expected) in [(json!([[], ["Total"]]), "[0,0,\"All\"]\n{\"total\":1}\n"), (json!([["Label"], []]), "[0,0,\"All\"]\n[0,1,\"N\"]\n{\"total\":2}\n")] {
        let lines = api.post(&format!("{cube}/cells/export"), json!({"area": area, "consolidate": false})).await.text().await.unwrap();
        assert_eq!(lines, expected);
    }
}

#[tokio::test]
async fn a_number_beyond_the_range_is_refused_and_nothing_is_written() {
    let api = Api::spawn().await;
    let (_, cube) = api.fixture().await;
    let cells = format!("{cube}/cells");
    ok(api.put(&cells, json!({"items": [{"path": ["North", "Jan"], "value": 1e308}]})).await).await;
    let add = json!({"mode": "add", "items": [{"path": ["South", "Jan"], "value": 1}, {"path": ["North", "Feb"], "value": 0}, {"path": ["North", "Jan"], "value": 1e308}]});
    let r = api.put(&cells, add).await;
    assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(problem(r).await["index"], 2);
    // A splash whose factor would be infinite.
    ok(api.put(&cells, json!({"items": [{"path": ["North", "Jan"], "value": 1e-300}]})).await).await;
    assert_eq!(api.put(&cells, json!({"items": [{"path": ["Total", "Q1"], "value": 1e300}]})).await.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(ok(api.get(&cells).await).await["items"], json!([{"path": [1, 0], "value": 1e-300}]));
}

#[tokio::test]
async fn a_renamed_database_keeps_its_name_when_the_registry_is_rebuilt() {
    let dir = temp_dir("rename");
    let api = Api::spawn_state(fluxolap_engine::AppState::load_from_dir(&dir).unwrap()).await;
    api.fixture().await;
    ok(api.send(reqwest::Method::POST, "/save", None).await).await;
    assert_eq!(ok(api.patch("/databases/0", json!({"name": "Renamed"})).await).await["name"], "Renamed");
    ok(api.send(reqwest::Method::POST, "/save", None).await).await;
    std::fs::remove_file(dir.join("registry.bin.zst")).unwrap();
    let state = fluxolap_engine::AppState::load_from_dir(&dir).unwrap();
    assert!(state.databases.read().unwrap().find_by_name("Renamed").is_some());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_page_of_another_site_can_not_import_or_save() {
    let api = Api::spawn().await;
    api.fixture().await;
    let file = api.get("/databases/0/export").await.bytes().await.unwrap();
    ok(api.delete("/databases/0").await).await;
    let post = |path: &str| api.client.post(format!("{}{path}", api.base)).header("Origin", "http://evil.example");
    let r = post("/databases/import").header("Content-Type", "text/plain").body(file).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert_eq!(problem(r).await["code"], "origin_not_allowed");
    assert_eq!(post("/save").send().await.unwrap().status(), StatusCode::FORBIDDEN);
    assert_eq!(ok(api.get("/databases").await).await["total"], 0);

    let local = spawn_with(fluxolap_api::Options { hosts: fluxolap_api::Hosts::parse("", "127.0.0.1"), ..Default::default() }).await;
    let r = Client::new().get(format!("{local}/api/v1/databases")).header("Host", "evil.example:7777").send().await.unwrap();
    assert_eq!(problem(r).await["code"], "host_not_allowed");
    assert_eq!(Client::new().get(format!("{local}/api/v1/databases")).send().await.unwrap().status(), StatusCode::OK);
}

#[tokio::test]
async fn a_cube_can_be_compacted() {
    let api = Api::spawn().await;
    let (_, cube) = api.fixture().await;
    ok(api.put(&format!("{cube}/cells"), json!({"items": [{"path": ["North", "Jan"], "value": 5}, {"path": ["South", "Feb"], "value": 7}]})).await).await;
    let cells = ok(api.get(&format!("{cube}/cells")).await).await;
    assert_eq!(api.send(reqwest::Method::POST, &format!("{cube}/compact"), None).await.status(), StatusCode::NO_CONTENT);
    let stats = ok(api.get("/stats").await).await;
    let revenue = stats["databases"][0]["cubes"].as_array().unwrap().iter().find(|c| c["name"] == "Revenue").unwrap().clone();
    assert_eq!((revenue["hot_cells"].clone(), revenue["cold_cells"].clone()), (json!(0), json!(2)));
    assert_eq!(ok(api.get(&format!("{cube}/cells")).await).await, cells);
    assert_eq!(api.send(reqwest::Method::POST, "/databases/0/cubes/99/compact", None).await.status(), StatusCode::NOT_FOUND);
}

/// Both answering threads would wait for the lock, and a request that needs none for them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_that_wait_for_a_lock_do_not_keep_the_server_from_answering() {
    let state = fluxolap_engine::AppState::new();
    let api = Api::spawn_state(state.clone()).await;
    let (dim, _) = api.fixture().await;
    let loaded = state.loaded.read().unwrap().values().next().unwrap().clone();
    let (locked, is_locked) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _guard = loaded.dimensions.write().unwrap();
        locked.send(()).unwrap();
        let _ = released.recv_timeout(std::time::Duration::from_secs(20));
    });
    is_locked.recv().unwrap();
    let waiting: Vec<_> = (0..8)
        .map(|_| {
            let (client, url) = (api.client.clone(), format!("{}{dim}", api.base));
            tokio::spawn(async move { client.get(url).send().await.unwrap().status() })
        })
        .collect();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let answer = tokio::time::timeout(std::time::Duration::from_secs(5), api.get("/openapi.json")).await;
    release.send(()).unwrap();
    holder.join().unwrap();
    assert!(answer.is_ok_and(|r| r.status() == StatusCode::OK));
    for w in waiting {
        assert_eq!(w.await.unwrap(), StatusCode::OK);
    }
}
