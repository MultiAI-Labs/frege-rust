//! Start a slow tool as a task, follow it, and give up politely.
//!
//! ```sh
//! FREGE_API_KEY=frege_sk_… FREGE_PROJECT_ID=3 cargo run --example long_running
//! ```

use std::error::Error;
use std::time::Duration;

use frege::{Error as FregeError, TaskStatus};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let frege = frege::Client::new(std::env::var("FREGE_API_KEY")?)?;
    let project_id: i64 = std::env::var("FREGE_PROJECT_ID")?.parse()?;

    let started = frege
        .invoke(project_id, "generate_statement")
        .arg("year", 2026)
        .send_as_task()
        .await?;
    println!("started {} ({})", started.task_id, started.status);

    match frege
        .wait_for_task(project_id, &started.task_id, Duration::from_secs(120))
        .await
    {
        Ok(task) if task.status == TaskStatus::Completed => {
            if let Some(result) = task.tool_result()? {
                println!("upstream answered {}: {}", result.status_code, result.body);
            }
        }
        Ok(task) => {
            println!("{}: {}", task.status, task.status_message);
        }
        // The wait timed out; the task itself is still running on Frege.
        Err(FregeError::TaskTimeout { task_id, .. }) => {
            println!("still going after two minutes; asking it to stop");
            frege.cancel_task(project_id, &task_id).await?;
        }
        Err(err) => return Err(err.into()),
    }

    Ok(())
}
