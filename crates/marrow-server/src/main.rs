//! The `marrow-server` binary: run the served backbone, or manage its per-user tokens.

use std::path::PathBuf;

fn main() {
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().map(String::as_str) == Some("token") {
        args.next();
        return token_cmd(args.collect());
    }
    let (mut port, mut data_dir, mut token, mut insecure) = (None, None, None, false);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--port" => port = args.next().and_then(|s| s.parse().ok()),
            "--data-dir" => data_dir = args.next().map(PathBuf::from),
            "--token" => token = args.next(),
            "--insecure" => insecure = true,
            "-h" | "--help" => return help(),
            _ => {}
        }
    }
    let port = port
        .or_else(|| std::env::var("PORT").ok().and_then(|s| s.parse().ok()))
        .unwrap_or(8787);
    let cfg = marrow_server::config_from(data_dir, token);
    // Without a credential every request is authorized, so never expose that to the network by
    // default: bind loopback unless a token is set (or --insecure is passed for a trusted network).
    let host = if cfg.requires_auth() || insecure {
        "0.0.0.0"
    } else {
        eprintln!(
            "marrow-server: no MARROW_TOKEN or tokens.toml — binding 127.0.0.1 only. Add a token to serve other devices, or pass --insecure to force 0.0.0.0."
        );
        "127.0.0.1"
    };
    if let Err(e) = marrow_server::serve(cfg, &format!("{host}:{port}")) {
        eprintln!("marrow-server: {e}");
        std::process::exit(1);
    }
}

/// `token add <name> --spaces a,b` | `token revoke <name>` | `token list`, all with `--data-dir`.
fn token_cmd(argv: Vec<String>) {
    let mut data_dir = None;
    let mut spaces = Vec::new();
    let mut words = Vec::new();
    let mut it = argv.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--data-dir" => data_dir = it.next().map(PathBuf::from),
            "--spaces" => {
                spaces = it
                    .next()
                    .unwrap_or_default()
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            }
            _ => words.push(a),
        }
    }
    let dir = marrow_server::config_from(data_dir, None).data_dir;
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    use marrow_server::auth;
    let result = match words.as_slice() {
        ["add", name] => auth::add_token(&dir, name, &spaces).map(|t| {
            format!("{t}\n(shown once: give it to {name}; only its hash is stored)")
        }),
        ["revoke", name] => auth::revoke_token(&dir, name).map(|found| {
            if found {
                format!("revoked {name}")
            } else {
                format!("no token named {name}")
            }
        }),
        ["list"] => auth::list_tokens(&dir).map(|ts| {
            ts.iter()
                .map(|t| {
                    let state = if t.revoked { "revoked" } else { "active" };
                    format!("{}\t{}\t{}", t.name, t.spaces.join(","), state)
                })
                .collect::<Vec<_>>()
                .join("\n")
        }),
        _ => Err("usage: marrow-server token add <name> --spaces a,b | revoke <name> | list  [--data-dir DIR]".into()),
    };
    match result {
        Ok(out) => println!("{out}"),
        Err(e) => {
            eprintln!("marrow-server: {e}");
            std::process::exit(1);
        }
    }
}

fn help() {
    println!(
        "marrow-server — the shared Marrow backbone across devices.\n\n\
         Usage: marrow-server [--port N] [--data-dir DIR] [--token SECRET] [--insecure]\n\
         \x20      marrow-server token add <name> --spaces a,b   (or '*' for every space)\n\
         \x20      marrow-server token revoke <name> | token list\n\n\
         Env: PORT, MARROW_DATA, MARROW_TOKEN (admin token), MARROW_RATE_LIMIT (requests/min per token, 0 = off).\n\
         Per-user tokens live hashed in <data-dir>/tokens.toml; revocation applies immediately.\n\
         Devices connect by pointing their agent's Marrow at this URL (MARROW_REMOTE)."
    );
}
