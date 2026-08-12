//! List a project's tools and run one of them.
//!
//! ```sh
//! FREGE_API_KEY=frege_sk_… FREGE_PROJECT_ID=3 cargo run --example invoke
//! ```

use std::error::Error;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let frege = frege::Client::new(std::env::var("FREGE_API_KEY")?)?;
    let project_id: i64 = std::env::var("FREGE_PROJECT_ID")?.parse()?;

    println!("tools in project {project_id}:");
    for operation in frege.list_operations(project_id).await? {
        println!(
            "  {:<28} {:<6} {:<32} {}",
            operation.tool_name, operation.method, operation.path, operation.summary
        );
    }

    let profile = frege
        .invoke(project_id, "get_account_profile")
        .send()
        .await?;

    println!("\nupstream answered {}", profile.status_code);
    match profile.json() {
        Some(json) => println!("{json:#}"),
        None => println!("{}", profile.body),
    }

    Ok(())
}
