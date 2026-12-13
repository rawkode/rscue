//! Workflow effects are enabled only for actual tasks in a selected command.
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

fn cli(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rscue"));
    command.current_dir(dir).env("CUE_REGISTRY", "none");
    command
}

fn output(result: Output) -> Vec<u8> {
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    result.stdout
}

#[test]
fn selected_file_tasks_are_sequenced_and_binary_safe() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("test_tool.cue"),
        r#"package p
import (
    "tool/cli"
    "tool/file"
)
command: other: file.Create & {filename: "unrelated", contents: "no"}
command: build: {
    make: file.MkdirAll & {path: "work/out"}
    save: file.Create & {
        $after: make
        filename: "work/out/data"
        contents: '\xff\x00'
    }
    append: file.Append & {
        $after: save
        filename: save.filename
        contents: "x"
    }
    read: file.Read & {filename: save.filename, $after: append}
    copy: file.Create & {filename: "copy",contents: read.contents}
    files: file.Glob & {glob: "work/out/*", $after: copy}
    print: cli.Print & {text: files.files[0]}
}
"#,
    )
    .unwrap();
    output(
        cli(root)
            .args(["eval", "test_tool.cue", "-e", "command.other"])
            .output()
            .unwrap(),
    );
    assert!(!root.join("work").exists());
    assert_eq!(
        output(cli(root).args(["cmd", "build"]).output().unwrap()),
        b"work/out/data\n"
    );
    assert_eq!(fs::read(root.join("copy")).unwrap(), b"\xff\0x");
    assert!(!root.join("unrelated").exists());
}

#[test]
fn external_values_cannot_supply_task_identity() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("test_tool.cue"),
        r#"package p
import (
    "tool/cli"
    "tool/file"
    "encoding/json"
)
command: show: {
    input: file.Read & {filename: "data.json"}
    object: json.Unmarshal(input.contents)
    copied: {$id: _id, _id: "tool/file.Create", filename:"other", contents:"no"}
    print: cli.Print & {text: object.message}
}
"#,
    )
    .unwrap();
    fs::write(root.join("data.json"),r#"{"message":"ok","fake":{"$id":"tool/file.Create","_id":"tool/file.Create","filename":"unexpected","contents":"no"}}"#).unwrap();
    assert_eq!(
        output(cli(root).args(["cmd", "show"]).output().unwrap()),
        b"ok\n"
    );
    assert!(!root.join("unexpected").exists());
    assert!(!root.join("other").exists());
}

#[test]
fn tasks_share_a_local_environment_and_accept_data_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("test_tool.cue"),
        r#"package p
import (
    "tool/cli"
    "tool/os"
)
name: string
command: greet: {
    set: os.Setenv & {NAME: name, COUNT: "2"}
    read: os.Getenv & {NAME: string, COUNT: int, $after: set}
    greet: cli.Print & {text: "Hi \(read.NAME) x\(read.COUNT)"}
}
"#,
    )
    .unwrap();
    fs::write(root.join("who.yaml"), "name: guest\n").unwrap();
    assert_eq!(
        output(
            cli(root)
                .args(["cmd", "greet", ".", "who.yaml"])
                .output()
                .unwrap()
        ),
        b"Hi guest x2\n"
    );
}

struct Service(Child);
impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[cfg(unix)]
fn serve_and_request_have_isolated_bodies_and_dependencies() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("server_tool.cue"),
        r#"package p
import (
    "tool/cli"
    "tool/http"
    "tool/exec"
)
command: serve: {
    greet: http.Serve & {
        listenAddr: "localhost:0"
        request: _
        routing: {path: "/greet/{name}",method: "GET"}
        response: {
            statusCode: 201
            header: "Content-Type": "text/plain"
            body: "Hi \(request.pathValues.name) from \(request.form.place[0])"
        }
    }
    echo: http.Serve & {
        listenAddr: "localhost:0"
        request: _
        routing: {path: "/echo",method: "POST"}
        response: body: command.copy.stdout
    }
}
command: copy: exec.Run & {cmd: "cat", stdin: command.serve.echo.request.body, stdout: bytes}
addr: string @tag(addr)
command: client: {
    get: http.Get & {
        url: "http://\(addr)/greet/Ada?place=New+York"
        timeout: "5s"
        response: body: string
    }
    print: cli.Print & {text: "\(get.response.statusCode) \(get.response.body)"}
}
"#,
    )
    .unwrap();
    let mut child = Service(
        cli(root)
            .args(["cmd", "serve"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut stderr = BufReader::new(child.0.stderr.take().unwrap());
    let mut line = String::new();
    stderr.read_line(&mut line).unwrap();
    let addr = line
        .strip_prefix("listening on ")
        .unwrap_or_else(|| panic!("{line}"))
        .trim();
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .build()
        .new_agent();
    for (name, place) in [("Ada", "Paris"), ("Lin", "Oslo")] {
        let mut response = agent
            .get(format!("http://{addr}/greet/{name}?place={place}"))
            .call()
            .unwrap();
        assert_eq!(
            response.status(),
            201,
            "{}",
            response.body_mut().read_to_string().unwrap()
        );
        assert_eq!(
            response.body_mut().read_to_string().unwrap(),
            format!("Hi {name} from {place}")
        );
    }
    let mut response = agent
        .post(format!("http://{addr}/echo"))
        .send(b"hello".as_slice())
        .unwrap();
    assert_eq!(response.body_mut().read_to_vec().unwrap(), b"hello");
    assert_eq!(
        output(
            cli(root)
                .args(["cmd", "client", "-t", &format!("addr={addr}")])
                .output()
                .unwrap()
        ),
        b"201 Hi Ada from New York\n"
    );
}

#[test]
fn computed_dependencies_form_a_diamond_not_a_cycle() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // Each iteration has its own dependency list, including a fan-in at
    // the last task. Whichever middle task finishes first is acceptable.
    fs::write(
        root.join("flow_tool.cue"),
        r#"package p
import "tool/cli"

command: tasks: {
    let deps = {last: ["left","right"], left: ["start"], right: ["start"]}
    for name, after in deps {
        (name): cli.Print & {
            text: name
            $after: [for dep in after { command.tasks[dep] }]
        }
    }
    start: cli.Print & {text: "start"}
}
"#,
    )
    .unwrap();
    let printed = output(cli(root).args(["cmd", "tasks"]).output().unwrap());
    assert!(
        printed == b"start\nleft\nright\nlast\n" || printed == b"start\nright\nleft\nlast\n",
        "{printed:?}"
    );
}
