use gateway::{ForceNode, Gateway, GatewayConfig};
use std::net::SocketAddr;

fn arg(name: &str) -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == name {
            return args.next();
        }
        if let Some(v) = a.strip_prefix(&format!("{name}=")) {
            return Some(v.to_owned());
        }
    }
    None
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("RSCODE_LOG").unwrap_or_else(|_| "info".into()))
        .init();
    let listen: SocketAddr = arg("--listen").unwrap_or_else(|| "127.0.0.1:0".into()).parse()?;
    let upstream = arg("--upstream").ok_or("missing --upstream http://127.0.0.1:<node-port>")?;
    let config = GatewayConfig {
        upstream: upstream.parse()?,
        force_node: ForceNode::parse(&std::env::var("RSCODE_FORCE_NODE").unwrap_or_default()),
    };
    let app = Gateway::new(config, gateway::native_registry())?.router();
    let listener = tokio::net::TcpListener::bind(listen).await?;
    // The desktop shell reads this line to learn the port.
    println!("rscode-gateway listening on http://{}", listener.local_addr()?);
    axum::serve(listener, app).await?;
    Ok(())
}
