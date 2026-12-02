use super::ctags::{
    create_private_temp_dir, extract_ctags_container, hydrate_ctags_defs, normalize_ctags_kind,
    parse_ctags_json_line, seed_ctags_cache_for_test, update_ctags_index,
};
use super::langs::{
    builtin_registry, extract_definitions, find_enclosing_container, registry_with_overlay_json,
    LANG_CSTYLE, LANG_DART, LANG_GO, LANG_JVM, LANG_LUA, LANG_OTHER, LANG_PHP, LANG_PYTHON,
    LANG_SWIFT,
};
use super::*;

fn mk_req(root: &Path, path: &str, line: usize, col: usize, symbol: Option<&str>) -> DefRequest {
    DefRequest {
        root: root.display().to_string(),
        path: path.to_string(),
        line,
        col,
        symbol: symbol.map(str::to_string),
        kind: None,
        path_text: None,
        container: None,
        content: None,
        limit: 30,
    }
}

#[test]
fn js_imports_alias_reexport_and_tsconfig() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    std::fs::create_dir_all(root.join("src/components")).unwrap();
    std::fs::create_dir_all(root.join("src/utils")).unwrap();
    std::fs::write(
        root.join("tsconfig.json"),
        "{\n  // alias config\n  \"compilerOptions\": { \"baseUrl\": \".\", \"paths\": { \"@/*\": [\"src/*\"] } }\n}",
    )
    .unwrap();
    std::fs::write(
        root.join("src/utils/nav.ts"),
        "export function helperFn(x: number) {\n  return x + 1;\n}\nexport const dup = () => 1;\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/utils/index.ts"),
        "export { helperFn as renamedHelper } from './nav';\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/components/App.tsx"),
        "import { renamedHelper } from '@/utils';\nexport function App() {\n  return renamedHelper(1);\n}\n",
    )
    .unwrap();

    let mut req = mk_req(root, "src/components/App.tsx", 3, 9, Some("renamedHelper"));
    let res = BuiltinNavProvider.definition(&req).unwrap();
    assert!(!res.at_definition);
    assert_eq!(res.locations[0].path, "src/utils/nav.ts");
    assert_eq!(res.locations[0].line, 1);
    assert_eq!(res.locations[0].source, "import");

    req.kind = Some("path".into());
    req.path_text = Some("@/utils/nav".into());
    req.symbol = None;
    let path_res = BuiltinNavProvider.definition(&req).unwrap();
    assert_eq!(path_res.locations[0].path, "src/utils/nav.ts");

    req.path_text = Some("src/utils/nav.ts:2:4".into());
    let line_res = BuiltinNavProvider.definition(&req).unwrap();
    assert_eq!(line_res.locations[0].path, "src/utils/nav.ts");
    assert_eq!(line_res.locations[0].line, 2);
    assert_eq!(line_res.locations[0].col, 3);
}

#[test]
fn rust_mod_use_container_ranking_and_at_definition() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/hub.rs"),
        "pub struct ClientHub;\nimpl ClientHub {\n    pub async fn call(&self, m: &str) {}\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/other.rs"),
        "pub struct Other;\nimpl Other {\n    pub fn call(&self) {}\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/main.rs"),
        "mod hub;\nmod other;\nuse crate::hub::ClientHub;\nfn run(h: &ClientHub) {\n    h.call(\"x\");\n}\n",
    )
    .unwrap();

    let mut req = mk_req(root, "src/main.rs", 1, 4, None);
    req.kind = Some("path".into());
    req.path_text = Some("mod:hub".into());
    let mod_res = BuiltinNavProvider.definition(&req).unwrap();
    assert_eq!(mod_res.locations[0].path, "src/hub.rs");

    let mut call_req = mk_req(root, "src/main.rs", 5, 6, Some("call"));
    call_req.container = Some("ClientHub".into());
    let call_res = BuiltinNavProvider.definition(&call_req).unwrap();
    assert_eq!(call_res.locations[0].path, "src/hub.rs");
    assert_eq!(
        call_res.locations[0].container.as_deref(),
        Some("ClientHub")
    );

    let def_site_req = mk_req(root, "src/hub.rs", 3, 17, Some("call"));
    let def_site_res = BuiltinNavProvider.definition(&def_site_req).unwrap();
    assert!(def_site_res.at_definition);

    let use_req = mk_req(root, "src/main.rs", 3, 16, Some("ClientHub"));
    let use_res = BuiltinNavProvider.definition(&use_req).unwrap();
    assert!(!use_res.at_definition);
    assert_eq!(use_res.locations[0].path, "src/hub.rs");
}

#[test]
fn python_and_go_extractors() {
    let reg = builtin_registry();
    let py = "class Worker:\n    def handle(self, x):\n        return x\n\ndef top_fn():\n    pass\n";
    let py_defs = extract_definitions(&reg, LANG_PYTHON, py);
    assert_eq!(py_defs.len(), 3);
    assert_eq!(py_defs[0].name, "Worker");
    assert_eq!(py_defs[1].name, "handle");
    assert_eq!(py_defs[1].container.as_deref(), Some("Worker"));
    assert_eq!(py_defs[2].name, "top_fn");

    let go = "package main\ntype Server struct{}\nfunc (s *Server) Serve() {}\nfunc NewServer() {}\n";
    let go_defs = extract_definitions(&reg, LANG_GO, go);
    assert_eq!(go_defs[0].name, "Server");
    assert_eq!(go_defs[1].name, "Serve");
    assert_eq!(go_defs[1].container.as_deref(), Some("Server"));
    assert_eq!(go_defs[2].name, "NewServer");
}

#[test]
fn lua_definitions_comments_locals_self_and_require() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    std::fs::create_dir_all(root.join("scripts/game/player")).unwrap();
    std::fs::create_dir_all(root.join("scripts/common")).unwrap();

    // Standard init.lua module with table literal methods and block comments
    std::fs::write(
        root.join("scripts/common/init.lua"),
        concat!(
            "--[[ block comment\n",
            "function fakeIgnored() end\n",
            "]]\n",
            "local text = [[\n",
            "function fakeInString() end\n",
            "]]\n",
            "local Common = {\n",
            "    VERSION = '1.0',\n",
            "    formatName = function(s)\n",
            "        return s\n",
            "    end,\n",
            "}\n",
            "return Common\n",
        ),
    )
    .unwrap();

    // Standard module with M:method / M.fn / self: call / lexical locals & shadowing
    let player_lua = concat!(
        "local Common = require('common')\n",
        "local Player = {}\n",
        "Player.MAX_HP = 100\n",
        "function Player:heal(amount)\n",
        "    local bonus = amount * 2\n",
        "    return self:applyDelta(bonus)\n",
        "end\n",
        "function Player:applyDelta(delta)\n",
        "    local Common = delta + 1\n",
        "    for i = 1, Common do\n",
        "        delta = delta + i\n",
        "    end\n",
        "    return delta + bonus\n",
        "end\n",
        "function Player.reset()\n",
        "    return Common.formatName('p')\n",
        "end\n",
        "local Other = {}\n",
        "function Other:applyDelta(x)\n",
        "    return x\n",
        "end\n",
        "return Player\n",
    );
    std::fs::write(root.join("scripts/game/player/core.lua"), player_lua).unwrap();

    // Consumer using dot-separated require (nested under scripts/ -> resolved via workspace suffix)
    let main_lua = concat!(
        "local Player = require(\"game.player.core\")\n",
        "local resetFn = require('game.player.core').reset\n",
        "local cfg = require 'common'\n",
        "local function run()\n",
        "    Player:heal(10)\n",
        "    resetFn()\n",
        "    return cfg.formatName('ok')\n",
        "end\n",
    );
    std::fs::write(root.join("scripts/main.lua"), main_lua).unwrap();

    // Comment & long-string decoys must never be indexed
    let ws = update_workspace_index(root);
    assert!(ws.lookup.query("fakeIgnored").is_empty());
    assert!(ws.lookup.query("fakeInString").is_empty());
    assert!(!ws.lookup.query("formatName").is_empty());

    // 1. `Player:heal` via `require("game.player.core")` -> `scripts/game/player/core.lua:4`
    let mut req = mk_req(root, "scripts/main.lua", 5, 11, Some("heal"));
    req.container = Some("Player".into());
    let res = BuiltinNavProvider.definition(&req).unwrap();
    assert_eq!(res.locations[0].path, "scripts/game/player/core.lua");
    assert_eq!(res.locations[0].line, 4);
    assert_eq!(res.locations[0].source, "import");

    // 2. Direct field import `local resetFn = require('game.player.core').reset`
    let res_field = BuiltinNavProvider
        .definition(&mk_req(root, "scripts/main.lua", 6, 4, Some("resetFn")))
        .unwrap();
    assert_eq!(res_field.locations[0].path, "scripts/game/player/core.lua");
    assert_eq!(res_field.locations[0].line, 15);
    assert_eq!(res_field.locations[0].symbol, "reset");
    assert_eq!(res_field.locations[0].source, "import");

    // 3. Paren-less `require 'common'` -> `scripts/common/init.lua` -> `formatName`
    let mut cfg_req = mk_req(root, "scripts/main.lua", 7, 15, Some("formatName"));
    cfg_req.container = Some("cfg".into());
    let res_cfg = BuiltinNavProvider.definition(&cfg_req).unwrap();
    assert_eq!(res_cfg.locations[0].path, "scripts/common/init.lua");
    assert_eq!(res_cfg.locations[0].line, 9);
    assert_eq!(res_cfg.locations[0].source, "import");

    // 4. Path click on dot-separated Lua require string `"game.player.core"`
    let mut path_req = mk_req(root, "scripts/main.lua", 1, 24, None);
    path_req.kind = Some("path".into());
    path_req.path_text = Some("game.player.core".into());
    let path_res = BuiltinNavProvider.definition(&path_req).unwrap();
    assert_eq!(path_res.locations[0].path, "scripts/game/player/core.lua");

    // 5. `self:applyDelta` inside `Player:heal` prefers `Player:applyDelta` over `Other:applyDelta`
    let mut self_req = mk_req(root, "scripts/game/player/core.lua", 6, 16, Some("applyDelta"));
    self_req.container = Some("self".into());
    let self_res = BuiltinNavProvider.definition(&self_req).unwrap();
    assert_eq!(self_res.locations[0].line, 8);
    assert_eq!(self_res.locations[0].container.as_deref(), Some("Player"));
    assert!(self_res.locations[0].score - self_res.locations[1].score >= 120);

    // 6. Local `Common` inside `applyDelta` shadows top-level `local Common = require('common')`
    let shadowed = BuiltinNavProvider
        .definition(&mk_req(root, "scripts/game/player/core.lua", 10, 15, Some("Common")))
        .unwrap();
    assert_eq!(shadowed.locations.len(), 1);
    assert_eq!(shadowed.locations[0].path, "scripts/game/player/core.lua");
    assert_eq!(shadowed.locations[0].line, 9);
    assert_eq!(shadowed.locations[0].source, "local");

    // 7. Numeric `for i = 1, Common do` binds `i` inside loop
    let loop_var = BuiltinNavProvider
        .definition(&mk_req(root, "scripts/game/player/core.lua", 11, 24, Some("i")))
        .unwrap();
    assert_eq!(loop_var.locations[0].line, 10);
    assert_eq!(loop_var.locations[0].source, "local");

    // 8. `local bonus` inside `Player:heal` must NOT leak into `Player:applyDelta`
    let leaked = BuiltinNavProvider
        .definition(&mk_req(root, "scripts/game/player/core.lua", 13, 19, Some("bonus")))
        .unwrap();
    assert!(leaked.locations.is_empty());

    // 9. `at_definition` is true on `function Player:heal(amount)` and references filter to `.lua`
    let at_def = BuiltinNavProvider
        .definition(&mk_req(root, "scripts/game/player/core.lua", 4, 16, Some("heal")))
        .unwrap();
    assert!(at_def.at_definition);

    std::fs::write(root.join("README.md"), "Mention heal in docs\n").unwrap();
    let refs = BuiltinNavProvider
        .references(&RefRequest {
            root: root.display().to_string(),
            path: "scripts/game/player/core.lua".into(),
            line: 4,
            col: 16,
            symbol: "heal".into(),
            content: None,
            include_declaration: false,
            context_lines: 1,
            limit: 50,
        })
        .unwrap();
    assert_eq!(refs.total_hits, 1);
    assert_eq!(refs.hits[0].path, "scripts/main.lua");
}

#[test]
fn swift_dart_zig_proto_sql_powershell_and_cpp_scala_extractors() {
    let reg = builtin_registry();
    let d = tempfile::tempdir().unwrap();
    let root = d.path();

    // Swift: types, extensions, methods, local params with external labels
    let swift_src = concat!(
        "public struct Engine {\n",
        "    let speed: Int = 1\n",
        "    public func start(with labelVal: Int) {\n",
        "        let doubled = labelVal * 2\n",
        "        print(doubled)\n",
        "    }\n",
        "}\n",
        "extension Engine {\n",
        "    func stop() {}\n",
        "}\n",
    );
    std::fs::write(root.join("Engine.swift"), swift_src).unwrap();
    let swift_defs = extract_definitions(&reg, LANG_SWIFT, swift_src);
    assert!(swift_defs.iter().any(|x| x.name == "Engine" && x.kind == "struct"));
    assert!(swift_defs.iter().any(|x| x.name == "start" && x.container.as_deref() == Some("Engine")));
    assert!(swift_defs.iter().any(|x| x.name == "stop" && x.container.as_deref() == Some("Engine")));
    // Local `doubled` inside `start` must not be indexed as a struct property
    assert!(!swift_defs.iter().any(|x| x.name == "doubled"));

    let swift_param = BuiltinNavProvider
        .definition(&mk_req(root, "Engine.swift", 4, 22, Some("labelVal")))
        .unwrap();
    assert_eq!(swift_param.locations[0].line, 3);
    assert_eq!(swift_param.locations[0].source, "local");

    // Dart: classes, mixins, methods, package:/relative imports
    std::fs::create_dir_all(root.join("lib/utils")).unwrap();
    std::fs::write(
        root.join("lib/utils/math.dart"),
        "class Calculator {\n  int add(int a, int b) {\n    return a + b;\n  }\n}\nint topSum(int x) => x;\n",
    )
    .unwrap();
    std::fs::write(
        root.join("lib/app.dart"),
        "import 'package:demo/utils/math.dart' as m;\nvoid main() {\n  m.topSum(1);\n}\n",
    )
    .unwrap();
    let mut dart_req = mk_req(root, "lib/app.dart", 3, 4, Some("topSum"));
    dart_req.container = Some("m".into());
    let dart_res = BuiltinNavProvider.definition(&dart_req).unwrap();
    assert_eq!(dart_res.locations[0].path, "lib/utils/math.dart");
    assert_eq!(dart_res.locations[0].line, 6);
    assert_eq!(dart_res.locations[0].source, "import");

    // Zig: struct/fn/@import tracking
    std::fs::create_dir_all(root.join("zig")).unwrap();
    std::fs::write(
        root.join("zig/util.zig"),
        "pub const Vec2 = struct {\n    pub fn zero() Vec2 { return .{}; }\n};\npub fn helper() void {}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("zig/main.zig"),
        "const util = @import(\"util.zig\");\npub fn main() void {\n    util.helper();\n}\n",
    )
    .unwrap();
    let mut zig_req = mk_req(root, "zig/main.zig", 3, 9, Some("helper"));
    zig_req.container = Some("util".into());
    let zig_res = BuiltinNavProvider.definition(&zig_req).unwrap();
    assert_eq!(zig_res.locations[0].path, "zig/util.zig");
    assert_eq!(zig_res.locations[0].line, 4);
    assert_eq!(zig_res.locations[0].source, "import");

    // Protobuf: message/service/rpc + import tracking
    std::fs::create_dir_all(root.join("proto")).unwrap();
    std::fs::write(
        root.join("proto/common.proto"),
        "syntax = \"proto3\";\nmessage UserId {\n  string id = 1;\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("proto/api.proto"),
        "syntax = \"proto3\";\nimport \"common.proto\";\nservice UserService {\n  rpc GetUser(UserId) returns (UserId);\n}\n",
    )
    .unwrap();
    let proto_res = BuiltinNavProvider
        .definition(&mk_req(root, "proto/api.proto", 4, 14, Some("UserId")))
        .unwrap();
    assert_eq!(proto_res.locations[0].path, "proto/common.proto");
    assert_eq!(proto_res.locations[0].line, 2);
    assert_eq!(proto_res.locations[0].source, "import");
    let api_defs = extract_definitions(
        &reg,
        "proto",
        &std::fs::read_to_string(root.join("proto/api.proto")).unwrap(),
    );
    assert!(api_defs.iter().any(|x| x.name == "GetUser" && x.container.as_deref() == Some("UserService")));

    // SQL: CREATE TABLE / VIEW / FUNCTION skipping comments
    let sql_src = concat!(
        "-- CREATE TABLE ignored_tbl (id int);\n",
        "/* CREATE VIEW ignored_view AS SELECT 1; */\n",
        "CREATE TABLE IF NOT EXISTS public.users (id INT);\n",
        "CREATE OR REPLACE FUNCTION calc_total(x INT) RETURNS INT AS $$ SELECT x; $$ LANGUAGE sql;\n",
    );
    let sql_defs = extract_definitions(&reg, "sql", sql_src);
    assert_eq!(sql_defs.len(), 2);
    assert_eq!(sql_defs[0].name, "users");
    assert_eq!(sql_defs[0].kind, "struct");
    assert_eq!(sql_defs[1].name, "calc_total");
    assert_eq!(sql_defs[1].kind, "function");

    // PowerShell: block comments `<# ... #>`, class, function
    let ps_src = concat!(
        "<#\n",
        "function Ignored-Fn {}\n",
        "#>\n",
        "class Deployer {\n",
        "}\n",
        "function Invoke-Build {\n",
        "    Write-Host 'ok'\n",
        "}\n",
    );
    let ps_defs = extract_definitions(&reg, "powershell", ps_src);
    assert_eq!(ps_defs.len(), 2);
    assert_eq!(ps_defs[0].name, "Deployer");
    assert_eq!(ps_defs[1].name, "Invoke-Build");

    // C++ out-of-line method container + Scala def/trait + C# struct
    assert_eq!(reg.lang_for_path("inc/widget.hh").as_ref(), LANG_CSTYLE);
    let cpp_defs = extract_definitions(
        &reg,
        LANG_CSTYLE,
        "class Widget {\n  void draw() {}\n};\nvoid Widget::resize(int w) {}\n",
    );
    assert!(cpp_defs.iter().any(|x| x.name == "draw" && x.container.as_deref() == Some("Widget")));
    assert!(cpp_defs.iter().any(|x| x.name == "resize" && x.container.as_deref() == Some("Widget")));

    let scala_defs = extract_definitions(
        &reg,
        LANG_JVM,
        "trait Runner {\n  def execute(x: Int): Int = x\n}\ncase class Job(id: Int)\n",
    );
    assert!(scala_defs.iter().any(|x| x.name == "Runner" && x.kind == "interface"));
    assert!(scala_defs.iter().any(|x| x.name == "execute" && x.container.as_deref() == Some("Runner")));
    assert!(scala_defs.iter().any(|x| x.name == "Job" && x.kind == "class"));
}

#[test]
fn custom_json_language_config_overlay_and_disable() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    std::fs::create_dir_all(root.join("contracts")).unwrap();
    std::fs::write(
        root.join("contracts/ERC20.sol"),
        "contract ERC20 {\n    function transfer(address to) public {}\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("contracts/Token.sol"),
        "import \"./ERC20.sol\";\ncontract Token {\n    function send(address to) public {\n        transfer(to);\n    }\n}\n",
    )
    .unwrap();

    // Without user overlay, `.sol` is unrecognized ("other")
    let base_reg = builtin_registry();
    assert_eq!(base_reg.lang_for_path("contracts/Token.sol").as_ref(), "other");
    let before = resolve_definition_with_reg(
        &base_reg,
        "builtin",
        &mk_req(root, "contracts/Token.sol", 4, 10, Some("transfer")),
    )
    .unwrap();
    assert!(before.locations.is_empty());

    // Add Solidity purely through JSON config (no Rust enum/code changes)
    let overlay = r#"{
      "languages": [
        {
          "id": "solidity",
          "extensions": ["sol"],
          "isCode": true,
          "scope": "brace",
          "comments": "slashStar",
          "export": "always",
          "importLine": { "prefixes": ["import "] },
          "moduleExtensions": [".sol"],
          "importPatterns": [
            { "pattern": "^\\s*import\\s+\"([^\"]+)\"", "pathGroup": 1 }
          ],
          "rules": [
            { "pattern": "^\\s*(?:abstract\\s+)?(?:contract|interface|library)\\s+([A-Za-z_]\\w*)", "kind": "class", "opensContainer": true },
            { "pattern": "^\\s*function\\s+([A-Za-z_]\\w*)\\s*\\(", "kind": "methodIfContainer" }
          ]
        },
        {
          "id": "sql",
          "disabled": true
        }
      ]
    }"#;
    let custom_reg = registry_with_overlay_json(overlay).unwrap();
    assert_eq!(custom_reg.lang_for_path("contracts/Token.sol").as_ref(), "solidity");
    assert_eq!(custom_reg.lang_for_path("schema.sql").as_ref(), "other");

    // Cache generation bump automatically re-indexes workspace and resolves import + definition
    let res = resolve_definition_with_reg(
        &custom_reg,
        "builtin",
        &mk_req(root, "contracts/Token.sol", 4, 10, Some("transfer")),
    )
    .unwrap();
    assert_eq!(res.locations[0].path, "contracts/ERC20.sol");
    assert_eq!(res.locations[0].line, 2);
    assert_eq!(res.locations[0].container.as_deref(), Some("ERC20"));
    assert_eq!(res.locations[0].source, "import");
}

#[test]
fn ctags_json_parsing_and_hydration() {
    let raw_lines = concat!(
        "{\"_type\":\"ptag\",\"name\":\"TAG_PROGRAM_NAME\",\"path\":\"Universal Ctags\"}\n",
        "{\"_type\":\"tag\",\"name\":\"compute\",\"path\":\"lib/math.ex\",\"line\":3,\"kind\":\"function\",\"scope\":\"App.Math\"}\n",
        "{\"_type\":\"tag\",\"name\":\"_priv\",\"path\":\"lib/math.ex\",\"line\":5,\"kind\":\"function\",\"scope\":\"App.Math\"}\n",
    );
    let entries: Vec<_> = raw_lines.lines().filter_map(parse_ctags_json_line).collect();
    assert_eq!(entries.len(), 2);
    assert_eq!(normalize_ctags_kind(entries[0].kind.as_deref()), "function");
    assert_eq!(
        extract_ctags_container(entries[0].scope.as_deref()).as_deref(),
        Some("Math")
    );
    assert_eq!(
        extract_ctags_container(Some("Outer::Inner")).as_deref(),
        Some("Inner")
    );

    let source = "defmodule App.Math do\n  # 🚀\n  def compute(x), do: x + 1\n\n  defp _priv, do: 0\nend\n";
    let defs = hydrate_ctags_defs(&entries, source);
    assert_eq!(defs.len(), 2);
    assert_eq!(defs[0].name, "compute");
    assert_eq!(defs[0].line, 3);
    assert_eq!(defs[0].col, 6);
    assert_eq!(defs[0].len, 7);
    assert_eq!(defs[0].container.as_deref(), Some("Math"));
    assert!(defs[0].exported);
    assert!(!defs[1].exported);
}

#[test]
fn dart_typed_locals_and_params_do_not_shadow_types() {
    let reg = builtin_registry();
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    std::fs::create_dir_all(root.join("lib")).unwrap();
    std::fs::write(
        root.join("lib/models.dart"),
        "class MyType {}\nclass User {}\n",
    )
    .unwrap();
    let svc = concat!(
        "import 'models.dart';\n",
        "final MyType topModel = MyType();\n",
        "class Service {\n",
        "  void run(MyType arg, {required User owner, int retry = 0}) {\n",
        "    final MyType item = arg;\n",
        "    final List<User> items = <User>[owner];\n",
        "    for (final User u in items) {\n",
        "      print(u);\n",
        "    }\n",
        "    print(item);\n",
        "    print(retry);\n",
        "    final MyType? other = null;\n",
        "  }\n",
        "}\n",
        "int add(int a, int b) => a + b;\n",
        "int calc(int a, {int b = 0}) => a + b;\n",
        "int calcWithMap(int a, {int b = 0}) => f({'x': 1}) + a + b;\n",
    );
    std::fs::write(root.join("lib/service.dart"), svc).unwrap();

    // Top-level typed declaration extracts variable name (`topModel`), never the type (`MyType`)
    let svc_defs = extract_definitions(&reg, LANG_DART, svc);
    assert!(svc_defs.iter().any(|x| x.name == "topModel" && x.kind == "const"));
    assert!(!svc_defs.iter().any(|x| x.name == "MyType"));

    // Clicking `MyType` on `final MyType item = arg;` must jump to `models.dart`, not be `at_definition`
    let ty_on_decl = BuiltinNavProvider
        .definition(&mk_req(root, "lib/service.dart", 5, 10, Some("MyType")))
        .unwrap();
    assert!(!ty_on_decl.at_definition);
    assert_eq!(ty_on_decl.locations[0].path, "lib/models.dart");
    assert_eq!(ty_on_decl.locations[0].line, 1);
    assert_eq!(ty_on_decl.locations[0].source, "import");

    // Clicking `User` inside `final List<User> items` must jump to `models.dart`
    let generic_ty = BuiltinNavProvider
        .definition(&mk_req(root, "lib/service.dart", 6, 15, Some("User")))
        .unwrap();
    assert!(!generic_ty.at_definition);
    assert_eq!(generic_ty.locations[0].path, "lib/models.dart");
    assert_eq!(generic_ty.locations[0].line, 2);

    // Later reference to `MyType` must not be shadowed by `final MyType item`
    let ty_later = BuiltinNavProvider
        .definition(&mk_req(root, "lib/service.dart", 12, 10, Some("MyType")))
        .unwrap();
    assert_eq!(ty_later.locations[0].path, "lib/models.dart");
    assert_eq!(ty_later.locations[0].line, 1);

    // Local variable `item`, loop variable `u`, positional param `arg`, named params `owner`/`retry`, arrow param `a`
    let item_loc = BuiltinNavProvider
        .definition(&mk_req(root, "lib/service.dart", 10, 10, Some("item")))
        .unwrap();
    assert_eq!(item_loc.locations[0].line, 5);
    assert_eq!(item_loc.locations[0].source, "local");

    let arg_loc = BuiltinNavProvider
        .definition(&mk_req(root, "lib/service.dart", 5, 24, Some("arg")))
        .unwrap();
    assert_eq!(arg_loc.locations[0].line, 4);
    assert_eq!(arg_loc.locations[0].source, "local");

    let owner_loc = BuiltinNavProvider
        .definition(&mk_req(root, "lib/service.dart", 6, 36, Some("owner")))
        .unwrap();
    assert_eq!(owner_loc.locations[0].line, 4);
    assert_eq!(owner_loc.locations[0].source, "local");

    let retry_loc = BuiltinNavProvider
        .definition(&mk_req(root, "lib/service.dart", 11, 10, Some("retry")))
        .unwrap();
    assert_eq!(retry_loc.locations[0].line, 4);
    assert_eq!(retry_loc.locations[0].source, "local");

    let loop_u = BuiltinNavProvider
        .definition(&mk_req(root, "lib/service.dart", 8, 12, Some("u")))
        .unwrap();
    assert_eq!(loop_u.locations[0].line, 7);
    assert_eq!(loop_u.locations[0].source, "local");

    let arrow_a = BuiltinNavProvider
        .definition(&mk_req(root, "lib/service.dart", 15, 25, Some("a")))
        .unwrap();
    assert_eq!(arrow_a.locations[0].line, 15);
    assert_eq!(arrow_a.locations[0].source, "local");

    // Single-line Dart arrow functions with named `{...}` params must resolve both positional & named params
    let named_arrow_a = BuiltinNavProvider
        .definition(&mk_req(root, "lib/service.dart", 16, 32, Some("a")))
        .unwrap();
    assert_eq!(named_arrow_a.locations[0].line, 16);
    assert_eq!(named_arrow_a.locations[0].col, 13);
    assert_eq!(named_arrow_a.locations[0].source, "local");

    let named_arrow_b = BuiltinNavProvider
        .definition(&mk_req(root, "lib/service.dart", 16, 36, Some("b")))
        .unwrap();
    assert_eq!(named_arrow_b.locations[0].line, 16);
    assert_eq!(named_arrow_b.locations[0].col, 21);
    assert_eq!(named_arrow_b.locations[0].source, "local");

    let map_arrow_b = BuiltinNavProvider
        .definition(&mk_req(root, "lib/service.dart", 17, 57, Some("b")))
        .unwrap();
    assert_eq!(map_arrow_b.locations[0].line, 17);
    assert_eq!(map_arrow_b.locations[0].col, 28);
    assert_eq!(map_arrow_b.locations[0].source, "local");

    // Single-line JS/TS destructured-param arrow functions (expression & block body)
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/arrow.ts"),
        "const sum = ({ x, y }: { x: number; y: number }) => x + y;\nconst blk = ({ x }: { x: number }) => { return x; };\n",
    )
    .unwrap();
    let ts_arrow_x = BuiltinNavProvider
        .definition(&mk_req(root, "src/arrow.ts", 1, 52, Some("x")))
        .unwrap();
    assert_eq!(ts_arrow_x.locations[0].line, 1);
    assert_eq!(ts_arrow_x.locations[0].col, 15);
    assert_eq!(ts_arrow_x.locations[0].source, "local");

    let ts_blk_x = BuiltinNavProvider
        .definition(&mk_req(root, "src/arrow.ts", 2, 47, Some("x")))
        .unwrap();
    assert_eq!(ts_blk_x.locations[0].line, 2);
    assert_eq!(ts_blk_x.locations[0].col, 15);
    assert_eq!(ts_blk_x.locations[0].source, "local");
}

#[test]
fn lua_int_div_else_branch_col0_blocks_and_member_alias_guard() {
    let reg = builtin_registry();
    // Lua 5.3+ `//` integer division inside table literal must not swallow closing `}`
    let div_src = concat!(
        "local t = { half = total // 2 }\n",
        "local function afterDiv()\n",
        "    return t.half\n",
        "end\n",
        "function TopAfterDiv()\n",
        "    return afterDiv()\n",
        "end\n",
    );
    let defs = extract_definitions(&reg, LANG_LUA, div_src);
    assert!(defs.iter().any(|x| x.name == "afterDiv" && x.kind == "function"));
    assert!(defs.iter().any(|x| x.name == "TopAfterDiv" && x.kind == "function"));

    // Column-0 `else` / `elseif` / `}` branch pruning + alias import container guard
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    std::fs::create_dir_all(root.join("lua/game")).unwrap();
    std::fs::create_dir_all(root.join("zig")).unwrap();
    std::fs::create_dir_all(root.join("lib/utils")).unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();

    std::fs::write(root.join("lua/game/config.lua"), "local M = {}\nreturn M\n").unwrap();
    let lua_main = concat!(
        "local config = require('game.config')\n",
        "local Player = {}\n",
        "Player.config = 42\n",
        "if cond then\n",
        "local config = 1\n",
        "local thenOnly = 2\n",
        "else\n",
        "print(config)\n",
        "print(thenOnly)\n",
        "end\n",
        "if a then\n",
        "local elifOnly = 1\n",
        "elseif b then\n",
        "print(elifOnly)\n",
        "end\n",
        "print(Player.config)\n",
    );
    std::fs::write(root.join("lua/main.lua"), lua_main).unwrap();

    // `config` inside `else` must NOT be shadowed by `local config = 1` in `then`
    let else_cfg = BuiltinNavProvider
        .definition(&mk_req(root, "lua/main.lua", 8, 6, Some("config")))
        .unwrap();
    assert_eq!(else_cfg.locations[0].path, "lua/game/config.lua");
    assert_eq!(else_cfg.locations[0].source, "import");

    // `thenOnly` must NOT leak into `else`
    let leaked_else = BuiltinNavProvider
        .definition(&mk_req(root, "lua/main.lua", 9, 6, Some("thenOnly")))
        .unwrap();
    assert!(leaked_else.locations.is_empty());

    // `elifOnly` must NOT leak across column-0 `elseif`
    let leaked_elif = BuiltinNavProvider
        .definition(&mk_req(root, "lua/main.lua", 14, 6, Some("elifOnly")))
        .unwrap();
    assert!(leaked_elif.locations.is_empty());

    // `Player.config` member access must NOT be hijacked by `local config = require('game.config')`
    let mut member_lua = mk_req(root, "lua/main.lua", 16, 13, Some("config"));
    member_lua.container = Some("Player".into());
    let member_lua_res = BuiltinNavProvider.definition(&member_lua).unwrap();
    assert_eq!(member_lua_res.locations[0].path, "lua/main.lua");
    assert_eq!(member_lua_res.locations[0].line, 3);
    assert_eq!(member_lua_res.locations[0].container.as_deref(), Some("Player"));

    // Column-0 `} else {` in brace languages must prune `if` branch locals
    std::fs::write(
        root.join("src/branch.ts"),
        "function f(c: boolean) {\nif (c) {\nconst branchVar = 1;\n} else {\nreturn branchVar;\n}\n}\n",
    )
    .unwrap();
    let ts_leak = BuiltinNavProvider
        .definition(&mk_req(root, "src/branch.ts", 5, 7, Some("branchVar")))
        .unwrap();
    assert!(ts_leak.locations.is_empty());

    // Zig & Dart aliased imports must NOT hijack `obj.alias` member accesses
    std::fs::write(root.join("zig/util.zig"), "pub fn helper() void {}\n").unwrap();
    std::fs::write(
        root.join("zig/app.zig"),
        "const util = @import(\"util.zig\");\nconst Box = struct {\n    pub fn util() void {}\n};\npub fn main() void {\n    Box.util();\n}\n",
    )
    .unwrap();
    let mut zig_member = mk_req(root, "zig/app.zig", 6, 8, Some("util"));
    zig_member.container = Some("Box".into());
    let zig_member_res = BuiltinNavProvider.definition(&zig_member).unwrap();
    assert_eq!(zig_member_res.locations[0].path, "zig/app.zig");
    assert_eq!(zig_member_res.locations[0].line, 3);

    std::fs::write(root.join("lib/utils/math.dart"), "int topSum(int x) => x;\n").unwrap();
    std::fs::write(
        root.join("lib/box.dart"),
        "import 'package:demo/utils/math.dart' as m;\nclass Box {\n  int m() => 1;\n}\nvoid main() {\n  Box().m();\n}\n",
    )
    .unwrap();
    let mut dart_member = mk_req(root, "lib/box.dart", 6, 8, Some("m"));
    dart_member.container = Some("Box".into());
    let dart_member_res = BuiltinNavProvider.definition(&dart_member).unwrap();
    assert_eq!(dart_member_res.locations[0].path, "lib/box.dart");
    assert_eq!(dart_member_res.locations[0].line, 3);
}

#[test]
fn comment_braces_and_cpp_enum_class_classification() {
    let reg = builtin_registry();

    // PowerShell `# {` and `<# { #>` comments must not skew brace depth
    let ps_src = concat!(
        "class HostCfg {\n",
        "    # unmatched { in hash comment\n",
        "    <# unmatched { in block comment #>\n",
        "    function Connect() {\n",
        "        $x = 1 # trailing {\n",
        "    }\n",
        "}\n",
        "function AfterHostCfg() {\n",
        "}\n",
    );
    let ps_defs = extract_definitions(&reg, "powershell", ps_src);
    let after_ps = ps_defs.iter().find(|d| d.name == "AfterHostCfg").unwrap();
    assert_eq!(after_ps.container, None);
    assert_eq!(
        find_enclosing_container(&reg, "powershell", ps_src, 5).as_deref(),
        Some("HostCfg")
    );
    assert_eq!(find_enclosing_container(&reg, "powershell", ps_src, 8), None);

    // PHP `# {` and inline `/* { */` comments must not skew brace depth
    let php_src = concat!(
        "class Svc {\n",
        "    # unmatched {\n",
        "    /* inline { comment */\n",
        "    public function run() {}\n",
        "}\n",
        "function topAfterSvc() {}\n",
    );
    let php_defs = extract_definitions(&reg, LANG_PHP, php_src);
    let run_php = php_defs.iter().find(|d| d.name == "run").unwrap();
    assert_eq!(run_php.container.as_deref(), Some("Svc"));
    let top_php = php_defs.iter().find(|d| d.name == "topAfterSvc").unwrap();
    assert_eq!(top_php.container, None);
    assert_eq!(find_enclosing_container(&reg, LANG_PHP, php_src, 6), None);

    // C++ `enum class` and `enum struct` must classify as `"enum"`, not `"class"` / `"struct"`
    let cpp_src = concat!(
        "enum class Color { Red };\n",
        "enum struct Mode : int { Fast };\n",
        "class Widget {};\n",
        "struct Point {};\n",
    );
    let cpp_defs = extract_definitions(&reg, LANG_CSTYLE, cpp_src);
    assert!(cpp_defs.iter().any(|x| x.name == "Color" && x.kind == "enum"));
    assert!(cpp_defs.iter().any(|x| x.name == "Mode" && x.kind == "enum"));
    assert!(cpp_defs.iter().any(|x| x.name == "Widget" && x.kind == "class"));
    assert!(cpp_defs.iter().any(|x| x.name == "Point" && x.kind == "struct"));
}

#[test]
fn ctags_failure_does_not_poison_cache_and_hot_reload_purges_claimed_exts() {
    let d = tempfile::tempdir().unwrap();
    let root = canon_clean(d.path()).unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/a.ml"), "let hello x = x\n").unwrap();
    std::fs::write(root.join("src/Token.sol"), "contract Token {}\n").unwrap();

    // 1. Failing ctags invocation must NOT cache empty IndexedFile entries
    let base_reg = builtin_registry();
    let failed_lookup = update_ctags_index(
        &base_reg,
        "__nonexistent_ctags_binary_for_test__",
        &root,
        &["src/a.ml".to_string()],
        Some("ml"),
    );
    assert!(failed_lookup.files.is_empty());

    // 2. Seed ctags cache with `.sol` and `.ml` under `base_reg`, then reload with `.sol` claimed
    let ml_meta = std::fs::metadata(root.join("src/a.ml")).unwrap();
    let sol_meta = std::fs::metadata(root.join("src/Token.sol")).unwrap();
    let mut seeded = HashMap::new();
    seeded.insert(
        "src/a.ml".to_string(),
        Arc::new(IndexedFile {
            mtime: mtime_ms(&ml_meta),
            size: ml_meta.len(),
            lang: Arc::from(LANG_OTHER),
            defs: vec![IndexedDef {
                name: "hello".into(),
                kind: "function",
                line: 1,
                col: 4,
                len: 5,
                container: None,
                exported: true,
                preview: "let hello x = x".into(),
            }],
        }),
    );
    seeded.insert(
        "src/Token.sol".to_string(),
        Arc::new(IndexedFile {
            mtime: mtime_ms(&sol_meta),
            size: sol_meta.len(),
            lang: Arc::from(LANG_OTHER),
            defs: vec![IndexedDef {
                name: "Token".into(),
                kind: "class",
                line: 1,
                col: 9,
                len: 5,
                container: None,
                exported: true,
                preview: "contract Token {}".into(),
            }],
        }),
    );
    seed_ctags_cache_for_test(&root, base_reg.generation, seeded);

    let overlay = r#"{ "languages": [{ "id": "solidity", "extensions": ["sol"] }] }"#;
    let custom_reg = registry_with_overlay_json(overlay).unwrap();
    let after = update_ctags_index(
        &custom_reg,
        "__nonexistent_ctags_binary_for_test__",
        &root,
        &["src/a.ml".to_string(), "src/Token.sol".to_string()],
        Some("ml"),
    );
    assert!(after.files.contains_key("src/a.ml"));
    assert!(!after.query("hello").is_empty());
    assert!(!after.files.contains_key("src/Token.sol"));
    assert!(after.query("Token").is_empty());

    // 3. Private temp dir helper creates the directory (mode 0700 on Unix)
    let priv_dir = root.join("priv-ctags-tmp");
    create_private_temp_dir(&priv_dir).unwrap();
    assert!(priv_dir.is_dir());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&priv_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
}

#[test]
fn references_and_incremental_cache_update() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/a.ts"), "export function fooBar() {}\n").unwrap();
    std::fs::write(
        root.join("src/b.ts"),
        "import { fooBar } from './a';\nconst a = 1;\nfooBar();\nconst b = 2;\n",
    )
    .unwrap();
    std::fs::write(root.join("notes.md"), "Mention fooBar in docs\n").unwrap();

    let ref_req = RefRequest {
        root: root.display().to_string(),
        path: "src/a.ts".into(),
        line: 1,
        col: 16,
        symbol: "fooBar".into(),
        content: None,
        include_declaration: false,
        context_lines: 1,
        limit: 50,
    };
    let refs = BuiltinNavProvider.references(&ref_req).unwrap();
    assert_eq!(refs.total_hits, 2);
    assert!(refs.hits.iter().all(|h| h.path == "src/b.ts"));
    let call_hit = refs.hits.iter().find(|h| h.line == 3).unwrap();
    assert_eq!(call_hit.context_start_line, 2);
    assert_eq!(call_hit.context.len(), 3);

    let _ = BuiltinNavProvider
        .definition(&mk_req(root, "src/b.ts", 3, 0, Some("fooBar")))
        .unwrap();
    std::fs::write(
        root.join("src/a.ts"),
        "export function bazQux(v: number) { return v + 1; }\n",
    )
    .unwrap();
    let after_edit = BuiltinNavProvider
        .definition(&mk_req(root, "src/b.ts", 3, 0, Some("bazQux")))
        .unwrap();
    assert_eq!(after_edit.locations[0].path, "src/a.ts");
    assert_eq!(after_edit.locations[0].line, 1);

    std::fs::remove_file(root.join("src/a.ts")).unwrap();
    let after_del = BuiltinNavProvider
        .definition(&mk_req(root, "src/b.ts", 3, 0, Some("bazQux")))
        .unwrap();
    assert!(after_del.locations.is_empty());
}

#[test]
fn non_bmp_utf16_cols_draft_truth_and_per_hit_decl_filter() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    let line1 = "export function emojiFn() { const s = \"🚀\"; return s.length + emojiFn(); }";
    let line2 = "export function wrap() { const p = \"🚀\"; const localSym = 1; return localSym; }";
    std::fs::write(root.join("src/emoji.ts"), format!("{line1}\n{line2}\n")).unwrap();

    let decl_u16 = utf16_col(line1, line1.find("emojiFn").unwrap());
    let call_u16 = utf16_col(line1, line1.rfind("emojiFn").unwrap());
    assert_eq!(
        call_u16,
        line1[..line1.rfind("emojiFn").unwrap()].chars().count() + 1
    );

    let local_decl_byte = line2.find("localSym").unwrap();
    let local_decl_u16 = utf16_col(line2, local_decl_byte);
    let local_call_u16 = utf16_col(line2, line2.rfind("localSym").unwrap());
    assert_eq!(local_decl_u16, line2[..local_decl_byte].chars().count() + 1);

    let at_def = BuiltinNavProvider
        .definition(&mk_req(root, "src/emoji.ts", 1, decl_u16, Some("emojiFn")))
        .unwrap();
    assert!(at_def.at_definition);

    let at_local_def = BuiltinNavProvider
        .definition(&mk_req(
            root,
            "src/emoji.ts",
            2,
            local_decl_u16,
            Some("localSym"),
        ))
        .unwrap();
    assert!(at_local_def.at_definition);

    let from_local_call = BuiltinNavProvider
        .definition(&mk_req(
            root,
            "src/emoji.ts",
            2,
            local_call_u16,
            Some("localSym"),
        ))
        .unwrap();
    assert!(!from_local_call.at_definition);
    assert_eq!(from_local_call.locations[0].col, local_decl_u16);
    assert_eq!(from_local_call.locations[0].len, 8);

    let from_call = BuiltinNavProvider
        .definition(&mk_req(root, "src/emoji.ts", 1, call_u16, Some("emojiFn")))
        .unwrap();
    assert!(!from_call.at_definition);
    assert_eq!(from_call.locations[0].col, decl_u16);
    assert_eq!(from_call.locations[0].len, 7);

    let refs = BuiltinNavProvider
        .references(&RefRequest {
            root: root.display().to_string(),
            path: "src/emoji.ts".into(),
            line: 1,
            col: decl_u16,
            symbol: "emojiFn".into(),
            content: None,
            include_declaration: false,
            context_lines: 0,
            limit: 50,
        })
        .unwrap();
    assert_eq!(refs.total_hits, 1);
    assert_eq!(refs.hits[0].col, call_u16);
    assert_eq!(refs.hits[0].len, 7);
    assert!(!refs.hits[0].is_definition);

    let refs_all = BuiltinNavProvider
        .references(&RefRequest {
            root: root.display().to_string(),
            path: "src/emoji.ts".into(),
            line: 1,
            col: decl_u16,
            symbol: "emojiFn".into(),
            content: None,
            include_declaration: true,
            context_lines: 0,
            limit: 50,
        })
        .unwrap();
    assert_eq!(refs_all.total_hits, 2);
    assert!(refs_all.hits[0].is_definition);
    assert_eq!(refs_all.hits[0].col, decl_u16);
    assert!(!refs_all.hits[1].is_definition);
    assert_eq!(refs_all.hits[1].col, call_u16);

    let mut draft_req = mk_req(root, "src/emoji.ts", 1, call_u16, Some("emojiFn"));
    draft_req.content = Some("export function otherFn() {}\notherFn();\n".into());
    let deleted_def = BuiltinNavProvider.definition(&draft_req).unwrap();
    assert!(deleted_def.locations.is_empty());

    let draft_refs = BuiltinNavProvider
        .references(&RefRequest {
            root: root.display().to_string(),
            path: "src/emoji.ts".into(),
            line: 1,
            col: 16,
            symbol: "otherFn".into(),
            content: draft_req.content.clone(),
            include_declaration: false,
            context_lines: 0,
            limit: 50,
        })
        .unwrap();
    assert_eq!(draft_refs.total_hits, 1);
    assert_eq!(draft_refs.hits[0].line, 2);
}

#[test]
fn lexical_shadowing_default_import_and_rust_submod() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    std::fs::create_dir_all(root.join("src/a")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    std::fs::write(
        root.join("src/mod.ts"),
        "export const Bar = 'unrelated';\nexport default function RealFoo() {\n  return 1;\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/reexport.ts"),
        "export { default } from './mod';\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/consumer.ts"),
        "import Bar from './reexport';\nfunction shadowFn(Bar: number) {\n  return Bar + 1;\n}\nfunction otherBlock() {\n  const innerOnly = 1;\n  return innerOnly;\n}\nfunction caller() {\n  const x = Bar();\n  return x + innerOnly;\n}\n",
    )
    .unwrap();

    let def_bar = BuiltinNavProvider
        .definition(&mk_req(root, "src/consumer.ts", 10, 12, Some("Bar")))
        .unwrap();
    assert_eq!(def_bar.locations[0].path, "src/mod.ts");
    assert_eq!(def_bar.locations[0].line, 2);
    assert_eq!(def_bar.locations[0].symbol, "RealFoo");

    let shadowed = BuiltinNavProvider
        .definition(&mk_req(root, "src/consumer.ts", 3, 9, Some("Bar")))
        .unwrap();
    assert_eq!(shadowed.locations.len(), 1);
    assert_eq!(shadowed.locations[0].path, "src/consumer.ts");
    assert_eq!(shadowed.locations[0].line, 2);
    assert_eq!(shadowed.locations[0].source, "local");

    let leaked = BuiltinNavProvider
        .definition(&mk_req(root, "src/consumer.ts", 11, 13, Some("innerOnly")))
        .unwrap();
    assert!(leaked.locations.is_empty());

    std::fs::write(root.join("src/b.rs"), "pub fn b_top() {}\n").unwrap();
    std::fs::write(root.join("src/a/b.rs"), "pub fn b_sub() {}\n").unwrap();
    std::fs::write(
        root.join("src/a.rs"),
        "mod b;\nuse self::b::b_sub;\nuse super::b::b_top;\n",
    )
    .unwrap();

    let mut mod_req = mk_req(root, "src/a.rs", 1, 4, None);
    mod_req.kind = Some("path".into());
    mod_req.path_text = Some("mod:b".into());
    let mod_res = BuiltinNavProvider.definition(&mod_req).unwrap();
    assert_eq!(mod_res.locations[0].path, "src/a/b.rs");

    let sub_use = BuiltinNavProvider
        .definition(&mk_req(root, "src/a.rs", 2, 14, Some("b_sub")))
        .unwrap();
    assert_eq!(sub_use.locations[0].path, "src/a/b.rs");

    std::fs::write(root.join("src/a/c.rs"), "use super::b::b_sub;\n").unwrap();
    let sup_use = BuiltinNavProvider
        .definition(&mk_req(root, "src/a/c.rs", 1, 14, Some("b_sub")))
        .unwrap();
    assert_eq!(sup_use.locations[0].path, "src/a/b.rs");
}

#[test]
fn dense_single_line_respects_limit_and_workspace_containment() {
    let ws = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = ws.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        outside.path().join("secret.ts"),
        "export const secretSym = 42;\n",
    )
    .unwrap();

    #[cfg(unix)]
    {
        let _ = std::os::unix::fs::symlink(outside.path(), root.join("ext"));
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(root.join("ext"))
            .arg(outside.path())
            .output();
    }

    let dense = format!("const keep = {};\n", vec!["denseSym"; 10_000].join(" + "));
    std::fs::write(root.join("src/dense.ts"), dense).unwrap();

    let dense_refs = BuiltinNavProvider
        .references(&RefRequest {
            root: root.display().to_string(),
            path: "src/dense.ts".into(),
            line: 1,
            col: 0,
            symbol: "denseSym".into(),
            content: None,
            include_declaration: true,
            context_lines: 0,
            limit: 5,
        })
        .unwrap();
    assert_eq!(dense_refs.hits.len(), 5);
    assert!(dense_refs.truncated);

    let esc_def = BuiltinNavProvider
        .definition(&mk_req(root, "src/dense.ts", 1, 0, Some("secretSym")))
        .unwrap();
    assert!(esc_def.locations.is_empty());

    let mut path_req = mk_req(root, "src/dense.ts", 1, 0, None);
    path_req.kind = Some("path".into());
    path_req.path_text = Some("ext/secret.ts".into());
    let esc_path = BuiltinNavProvider.definition(&path_req).unwrap();
    assert!(esc_path.locations.is_empty());

    let esc_refs = BuiltinNavProvider
        .references(&RefRequest {
            root: root.display().to_string(),
            path: "src/dense.ts".into(),
            line: 1,
            col: 0,
            symbol: "secretSym".into(),
            content: None,
            include_declaration: true,
            context_lines: 0,
            limit: 20,
        })
        .unwrap();
    assert_eq!(esc_refs.total_hits, 0);
}

#[test]
fn handle_confined_open_blocks_escaped_file_and_dir_symlinks() {
    let ws = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root_canon = canon_clean(ws.path()).unwrap();
    std::fs::create_dir_all(root_canon.join("src")).unwrap();
    std::fs::write(
        root_canon.join("src/ok.ts"),
        "export const insideSym = 1;\n",
    )
    .unwrap();
    std::fs::write(
        outside.path().join("outside.ts"),
        "export const leakFileSym = 9;\n",
    )
    .unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.path(), root_canon.join("ext_dir")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("outside.ts"),
            root_canon.join("src/leak.ts"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            root_canon.join("src/ok.ts"),
            root_canon.join("src/in_link.ts"),
        )
        .unwrap();
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(root_canon.join("ext_dir"))
            .arg(outside.path())
            .output();
        let _ = std::os::windows::fs::symlink_file(
            outside.path().join("outside.ts"),
            root_canon.join("src/leak.ts"),
        );
    }

    let dh = DirHandle::open_root(&root_canon).unwrap();
    assert!(dh.open_contained(&root_canon, "src/ok.ts").is_some());
    if root_canon.join("ext_dir/outside.ts").exists() {
        assert!(dh
            .open_contained(&root_canon, "ext_dir/outside.ts")
            .is_none());
    }
    if std::fs::symlink_metadata(root_canon.join("src/leak.ts")).is_ok() {
        assert!(dh.open_contained(&root_canon, "src/leak.ts").is_none());
    }
    #[cfg(unix)]
    assert!(dh.open_contained(&root_canon, "src/in_link.ts").is_some());

    let ws = update_workspace_index(&root_canon);
    assert!(ws.files.iter().any(|p| p == "src/ok.ts"));
    let hits = ws.lookup.query("leakFileSym");
    assert!(hits.is_empty());
}

#[test]
fn path_strictly_under_preserves_component_case() {
    assert!(path_strictly_under(
        Path::new("/tmp/parent/repo"),
        Path::new("/tmp/parent/repo/src/a.ts")
    ));
    assert!(!path_strictly_under(
        Path::new("/tmp/parent/repo"),
        Path::new("/tmp/parent/repo")
    ));
    assert!(!path_strictly_under(
        Path::new("/tmp/parent/repo"),
        Path::new("/tmp/parent/REPO/secret.ts")
    ));
    assert!(!path_strictly_under(
        Path::new("/tmp/parent/repo"),
        Path::new("/tmp/parent/repo2/a.ts")
    ));

    #[cfg(windows)]
    {
        assert!(path_strictly_under(
            Path::new(r"\\?\D:\parent\repo"),
            Path::new(r"\\?\D:\parent\repo\src\a.ts"),
        ));
        assert!(!path_strictly_under(
            Path::new(r"\\?\D:\parent\repo"),
            Path::new(r"\\?\D:\parent\REPO\secret.ts"),
        ));
        assert!(!path_strictly_under(
            Path::new(r"D:\parent\repo"),
            Path::new(r"D:\parent\REPO\secret.ts"),
        ));
    }
}

#[cfg(windows)]
#[test]
fn windows_case_sensitive_sibling_dir_is_rejected() {
    let base = tempfile::tempdir().unwrap();
    let parent = base.path().join("cs_parent");
    std::fs::create_dir_all(&parent).unwrap();
    let cs_ok = std::process::Command::new("fsutil")
        .args(["file", "setCaseSensitiveInfo"])
        .arg(&parent)
        .arg("enable")
        .output()
        .is_ok_and(|o| o.status.success());

    let repo = parent.join("repo");
    let sibling_upper = parent.join("REPO");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/ok.ts"), "export const insideCaseSym = 1;\n").unwrap();

    let distinct_case_dirs = cs_ok && std::fs::create_dir(&sibling_upper).is_ok();
    let outside_dir = if distinct_case_dirs {
        assert!(!repo.join("secret.ts").exists());
        std::fs::write(
            sibling_upper.join("secret.ts"),
            "export const secretCaseSym = 9;\n",
        )
        .unwrap();
        assert!(!repo.join("secret.ts").exists());
        sibling_upper
    } else {
        eprintln!("note: fsutil case-sensitive directory unavailable on this host; verifying handle-based junction containment");
        let fallback = base.path().join("outside");
        std::fs::create_dir_all(&fallback).unwrap();
        std::fs::write(
            fallback.join("secret.ts"),
            "export const secretCaseSym = 9;\n",
        )
        .unwrap();
        fallback
    };

    let mklink_out = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(repo.join("ext"))
        .arg(&outside_dir)
        .output()
        .unwrap();
    assert!(
        mklink_out.status.success(),
        "mklink failed: {}",
        String::from_utf8_lossy(&mklink_out.stderr)
    );

    let repo_canon = canon_clean(&repo).unwrap();
    let dh = DirHandle::open_root(&repo_canon).unwrap();
    assert!(dh.open_contained(&repo_canon, "src/ok.ts").is_some());
    assert!(dh.open_contained(&repo_canon, "ext/secret.ts").is_none());

    let ws = update_workspace_index(&repo_canon);
    assert!(!ws.lookup.query("insideCaseSym").is_empty());
    assert!(ws.lookup.query("secretCaseSym").is_empty());
}

#[test]
fn concurrent_workspace_index_updates_preserve_newer_files() {
    let ws = tempfile::tempdir().unwrap();
    let root = canon_clean(ws.path()).unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/a.ts"), "export const initialRaceSym = 1;\n").unwrap();

    assert!(!update_workspace_index(&root)
        .lookup
        .query("initialRaceSym")
        .is_empty());

    let barrier = Arc::new(std::sync::Barrier::new(2));
    let root1 = root.clone();
    let b1 = barrier.clone();
    let t1 = std::thread::spawn(move || {
        b1.wait();
        for _ in 0..4 {
            update_workspace_index(&root1);
        }
    });

    let root2 = root.clone();
    let b2 = barrier;
    let t2 = std::thread::spawn(move || {
        b2.wait();
        std::fs::write(
            root2.join("src/a.ts"),
            "export const updatedAfterRaceSym = 3;\n",
        )
        .unwrap();
        std::fs::write(root2.join("src/b.ts"), "export const addedRaceSym = 2;\n").unwrap();
        crate::fsapi::invalidate_file_list_cache(&root2);
        update_workspace_index(&root2);
    });

    t1.join().unwrap();
    t2.join().unwrap();

    let ws = update_workspace_index(&root);
    assert!(ws.lookup.query("initialRaceSym").is_empty());
    assert!(!ws.lookup.query("updatedAfterRaceSym").is_empty());
    assert!(!ws.lookup.query("addedRaceSym").is_empty());
}

#[test]
fn evicted_workspace_refresh_preserves_unchanged_definitions() {
    let w1_tmp = tempfile::tempdir().unwrap();
    let w1 = canon_clean(w1_tmp.path()).unwrap();
    std::fs::create_dir_all(w1.join("src")).unwrap();
    std::fs::write(
        w1.join("src/keep.ts"),
        "export const keepAfterEvictSym = 1;\n",
    )
    .unwrap();
    std::fs::write(w1.join("src/change.ts"), "export const oldChangeSym = 1;\n").unwrap();

    let before = update_workspace_index(&w1);
    assert!(!before.lookup.query("keepAfterEvictSym").is_empty());
    assert!(!before.lookup.query("oldChangeSym").is_empty());

    std::fs::write(
        w1.join("src/change.ts"),
        "export const newChangeSym = 200;\n",
    )
    .unwrap();
    let mut other_tmps = Vec::new();
    let after = update_workspace_index_inner(&w1, || {
        for i in 0..MAX_CACHED_WORKSPACES {
            let d = tempfile::tempdir().unwrap();
            let r = canon_clean(d.path()).unwrap();
            std::fs::create_dir_all(r.join("src")).unwrap();
            std::fs::write(
                r.join("src/d.ts"),
                format!("export const otherWs{i}Sym = {i};\n"),
            )
            .unwrap();
            update_workspace_index(&r);
            other_tmps.push(d);
        }
    });

    assert!(after.lookup.query("oldChangeSym").is_empty());
    assert!(!after.lookup.query("newChangeSym").is_empty());
    assert!(!after.lookup.query("keepAfterEvictSym").is_empty());
    assert!(!before.lookup.query("oldChangeSym").is_empty());
    drop(other_tmps);
}

#[cfg(unix)]
#[test]
fn unix_open_root_rejects_symlink_component() {
    let tmp = tempfile::tempdir().unwrap();
    let base = canon_clean(tmp.path()).unwrap();
    let real = base.join("real");
    let sub = real.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let link_leaf = base.join("link_leaf");
    let link_anc = base.join("link_anc");
    std::os::unix::fs::symlink(&sub, &link_leaf).unwrap();
    std::os::unix::fs::symlink(&real, &link_anc).unwrap();

    assert!(DirHandle::open_root(&sub).is_some());
    assert!(DirHandle::open_root(&link_leaf).is_none());
    assert!(DirHandle::open_root(&link_anc.join("sub")).is_none());
}

#[cfg(unix)]
#[test]
fn unix_open_root_and_rel_allow_execute_only_dirs() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let base = canon_clean(tmp.path()).unwrap();
    let anc = base.join("anc");
    let repo = anc.join("repo");
    let sub = repo.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let target = sub.join("a.ts");
    std::fs::write(&target, "export const x = 1;\n").unwrap();

    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o111)).unwrap();
    std::fs::set_permissions(&anc, std::fs::Permissions::from_mode(0o111)).unwrap();

    let root_handle = DirHandle::open_root(&repo);
    let opened = root_handle
        .as_ref()
        .and_then(|h| h.open_contained(&repo, "sub/a.ts"));

    std::fs::set_permissions(&anc, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(root_handle.is_some());
    assert!(opened.is_some());
}

#[cfg(unix)]
#[test]
fn unix_backslash_filename_is_preserved_not_split() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canon_clean(tmp.path()).unwrap();
    let nested_dir = root.join("src").join("a");
    std::fs::create_dir_all(&nested_dir).unwrap();
    std::fs::write(
        root.join("src").join(r"a\b.ts"),
        "export const backslashFileSym = 1;\n",
    )
    .unwrap();
    std::fs::write(
        nested_dir.join("b.ts"),
        "export const nestedDecoySym = 2;\n",
    )
    .unwrap();

    let rel_bs = normalize_rel_path(&root, None, r"src/a\b.ts");
    assert_eq!(rel_bs, r"src/a\b.ts");
    assert_eq!(
        join_abs(&root, &rel_bs),
        root.join("src").join(r"a\b.ts").display().to_string()
    );

    let handle = DirHandle::open_root(&root).unwrap();
    let (file, _) = handle.open_contained(&root, r"src/a\b.ts").unwrap();
    assert!(read_text_from_file(file)
        .unwrap()
        .contains("backslashFileSym"));

    let ws = update_workspace_index(&root);
    let bs_hits = ws.lookup.query("backslashFileSym");
    let decoy_hits = ws.lookup.query("nestedDecoySym");
    assert_eq!(bs_hits.len(), 1);
    assert_eq!(bs_hits[0].0, r"src/a\b.ts");
    assert_eq!(decoy_hits.len(), 1);
    assert_eq!(decoy_hits[0].0, "src/a/b.ts");
}

#[test]
fn rust_use_alias_resolves_original_symbol_and_module_aliases() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canon_clean(tmp.path()).unwrap();
    std::fs::create_dir_all(root.join("src/helpers")).unwrap();
    std::fs::write(
        root.join("src/helpers/mod.rs"),
        "pub mod sub;\npub fn compute_metric() -> i32 { 1 }\npub struct MetricType;\nimpl MetricType {\n    pub fn build() -> Self { Self }\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/helpers/sub.rs"),
        "pub fn inner_helper() -> i32 { 2 }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/decoy.rs"),
        "pub fn metric_alias() {}\npub fn mod_alias() {}\n",
    )
    .unwrap();
    let main_rs = concat!(
        "use crate::helpers::compute_metric as metric_alias;\n",
        "use crate::helpers::{MetricType as MT, sub as mod_alias};\n",
        "fn run() {\n",
        "    let _ = metric_alias();\n",
        "    let _ = MT::build();\n",
        "    let _ = mod_alias::inner_helper();\n",
        "}\n",
    );
    std::fs::write(root.join("src/main.rs"), main_rs).unwrap();
    update_workspace_index(&root);

    let prov = BuiltinNavProvider;
    let res = prov
        .definition(&DefRequest {
            root: root.display().to_string(),
            path: "src/main.rs".into(),
            line: 4,
            col: 12,
            symbol: Some("metric_alias".into()),
            kind: None,
            path_text: None,
            container: None,
            content: Some(main_rs.into()),
            limit: 30,
        })
        .unwrap();
    assert!(!res.locations.is_empty());
    assert_eq!(res.locations[0].path, "src/helpers/mod.rs");
    assert_eq!(res.locations[0].symbol, "compute_metric");
    assert_eq!(res.locations[0].source, "import");

    let res_sub = prov
        .definition(&DefRequest {
            root: root.display().to_string(),
            path: "src/main.rs".into(),
            line: 6,
            col: 23,
            symbol: Some("inner_helper".into()),
            kind: None,
            path_text: None,
            container: Some("mod_alias".into()),
            content: Some(main_rs.into()),
            limit: 30,
        })
        .unwrap();
    assert!(!res_sub.locations.is_empty());
    assert_eq!(res_sub.locations[0].path, "src/helpers/sub.rs");
    assert_eq!(res_sub.locations[0].symbol, "inner_helper");
    assert_eq!(res_sub.locations[0].source, "import");

    let res_mt = prov
        .definition(&DefRequest {
            root: root.display().to_string(),
            path: "src/main.rs".into(),
            line: 5,
            col: 16,
            symbol: Some("build".into()),
            kind: None,
            path_text: None,
            container: Some("MT".into()),
            content: Some(main_rs.into()),
            limit: 30,
        })
        .unwrap();
    assert!(!res_mt.locations.is_empty());
    assert_eq!(res_mt.locations[0].path, "src/helpers/mod.rs");
    assert_eq!(res_mt.locations[0].symbol, "build");
    assert_eq!(res_mt.locations[0].source, "import");
}
