//! Run a tool as one connected end-customer, and tell the two failure kinds
//! apart: Frege refusing the call, and the customer's broker refusing it.
//!
//! ```sh
//! FREGE_API_KEY=frege_sk_… FREGE_PROJECT_ID=3 FREGE_CLIENT_ID=4711 \
//!   cargo run --example as_customer
//! ```

use std::error::Error;

use frege::Error as FregeError;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let frege = frege::Client::new(std::env::var("FREGE_API_KEY")?)?;
    let project_id: i64 = std::env::var("FREGE_PROJECT_ID")?.parse()?;
    let customer_id: i64 = std::env::var("FREGE_CLIENT_ID")?.parse()?;

    let call = frege
        .invoke(project_id, "list_orders")
        .arg("status", "filled")
        .arg("limit", 20)
        .as_customer(customer_id)
        .send()
        .await;

    match call {
        Ok(result) if result.is_success() => match result.json() {
            Some(json) => println!("{json:#}"),
            None => println!("{}", result.body),
        },
        // The tool ran; the customer's broker said no. Their account, their
        // rules — surface it to whoever asked, do not retry it.
        Ok(result) => {
            eprintln!(
                "the broker answered {} for {}: {}",
                result.status_code, result.url, result.body
            );
        }
        // Frege said no: unknown tool, bad argument, revoked key, a customer
        // who has not finished connecting their account.
        Err(FregeError::Api(api)) => {
            eprintln!("frege refused the call: {api}");
            if api.is_validation() {
                for (field, problem) in &api.fields {
                    eprintln!("  {field}: {problem}");
                }
            }
            if let Some(request_id) = &api.request_id {
                eprintln!("  quote this to support: {request_id}");
            }
        }
        Err(err) => return Err(err.into()),
    }

    Ok(())
}
