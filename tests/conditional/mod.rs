use super::*;

#[test]
fn route_predicates_and_fallback_are_isolated() {
    let a = TestServer::start("selected", 200);
    let b = TestServer::start("default", 200);
    let proxy = Proxy::with_routes(&format!(
        r"site example.test {{
    route /api {{
        method GET PUT
        header X-Tier gold
        query color blue
        proxy http://127.0.0.1:{0}
    }}
    route regex ^/items/[0-9]+$ {{
        proxy http://127.0.0.1:{0}
    }}
    route /api -> http://127.0.0.1:{1}
    proxy http://127.0.0.1:{1}
}}",
        a.port, b.port
    ));
    let req = |method: &str, path: &str, headers: &str| {
        send(
            &mut connect(proxy.port),
            &format!("{method} {path} HTTP/1.1\r\nHost: example.test\r\n{headers}\r\n"),
        )
        .body
    };
    let gold = "X-Tier: gold\r\n";
    assert_eq!(req("GET", "/api?color=bl%75e", gold), b"selected");
    assert_eq!(req("POST", "/api?color=blue", gold), b"default");
    assert_eq!(req("GET", "/api?color=blue", ""), b"default");
    assert_eq!(req("GET", "/api?color=blue&color=red", gold), b"default");
    assert_eq!(
        req("GET", "/api?color=blue", "X-Tier: gold\r\nX-Tier: red\r\n"),
        b"default"
    );
    assert_eq!(req("GET", "/items/123", ""), b"selected");
    assert_eq!(req("GET", "/items/123x", ""), b"default");
    proxy.rewrite(
        0,
        "site example.test {\nroute regex [ {\n proxy http://127.0.0.1\n}\n}",
    );
    proxy.control("reload", false);
    assert_eq!(req("GET", "/items/123", ""), b"selected");
}
