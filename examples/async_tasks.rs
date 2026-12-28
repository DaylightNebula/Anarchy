//! Running async tasks from a world, and collecting their results in systems.
//!
//! Run with `cargo run --example async_tasks`.

use std::{fmt, time::Duration};

use anarchy::*;

/// An enemy, numbered in the order it was spawned.
///
/// Fields:
/// * 0: The enemy's number
#[derive(Debug, Component)]
struct Enemy(u32);

/// A level being loaded in the background.
///
/// Fields:
/// * 0: The task loading the level, which returns how many enemies it has
#[derive(Resource)]
struct LevelLoad(AsyncTask<anyhow::Result<u32>>);

// `AsyncTask` has no `Debug` of its own, and every resource needs one.
impl fmt::Debug for LevelLoad {
    /// Show whether the level has finished loading.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LevelLoad")
            .field("finished", &self.0.is_finished())
            .finish()
    }
}

/// The level once loaded, or `None` while waiting.
///
/// Fields:
/// * 0: How many enemies were spawned
#[derive(Debug, Resource)]
struct LoadedEnemies(Option<u32>);

/// Stand-in for reading a file or calling a server.
async fn load_level(name: &str) -> anyhow::Result<u32> {
    // This blocks one of the runtime's threads. Real tasks should `.await` instead.
    std::thread::sleep(Duration::from_millis(50));
    anyhow::ensure!(name == "dungeon", "no level named {name}");
    Ok(3)
}

/// Starts loading without waiting, so the rest of the systems keep running.
fn start_loading(world: World) {
    // a load is already running or done
    if world.has_resource::<LevelLoad>() { return; }

    match world.submit_async_task(|_world| load_level("dungeon")) {
        Ok(task) => world.insert_resource(LevelLoad(task)),
        Err(error) => eprintln!("could not start loading: {error:#}")
    }
}

/// Checks on the load once per run, and spawns the enemies when it finishes.
fn finish_loading(world: World, mut load: ResMut<LevelLoad>, mut loaded: ResMut<LoadedEnemies>) {
    // `None` means still running, or already collected
    let Some(result) = load.0.try_join() else { return };

    // the outer error is a panic or cancellation, the inner one is from `load_level`
    match result.and_then(|level| level) {
        Ok(enemies) => {
            for number in 0..enemies {
                world.spawn(EntityBuilder::new().push(Enemy(number)));
            }
            loaded.0 = Some(enemies);
        }
        Err(error) => eprintln!("level failed to load: {error:#}")
    }
}

/// Runs each kind of async task in turn.
fn main() -> anyhow::Result<()> {
    let world = World::default();

    // Optional, the first `submit_async_task` makes a runtime with 2 threads otherwise.
    world.insert_resource(AsyncWorldTasks::new(4)?);

    // Tasks get their own handle to the world. `join` blocks until the task is done.
    let task = world.submit_async_task(|world| async move {
        world.spawn(EntityBuilder::new().push(Enemy(100)))
    })?;
    let boss = task.join()?;
    println!("a task spawned entity {boss}");
    assert_eq!(world.get::<&Enemy>(boss)?.map(|enemy| enemy.0), Some(100));
    world.remove(boss);

    // Tasks can start and wait for other tasks. Use `.await` there, as `join` would panic.
    let task = world.submit_async_task(|world| async move {
        let first = world.submit_async_task(|_world| async { 1 })?;
        let second = world.submit_async_task(|_world| async { 2 })?;
        anyhow::Ok(first.await? + second.await?)
    })?;
    let total = task.join()??;
    println!("two tasks added up to {total}");
    assert_eq!(total, 3);

    // A cancelled task stops at its next `.await`, and joining it is an error.
    let task = world.submit_async_task(|_world| std::future::pending::<()>())?;
    task.cancel();
    assert!(task.join().is_err());

    // Systems aren't async, so one starts the task and another checks on it each run.
    world.insert_resource(LoadedEnemies(None));
    let mut graph = SystemGraph::new();
    graph.append_system(start_loading, SystemInstruction::default(), std::iter::empty())?;
    graph.append_system(finish_loading, after(start_loading), std::iter::empty())?;

    // Keep running until the level is in, giving up after a few seconds.
    let executor = SingleThreadedExecutor::new();
    let mut runs = 0;
    while world.resource::<LoadedEnemies>()?.0.is_none() {
        anyhow::ensure!(runs < 500, "the level never loaded");
        executor.run(&world, &graph)?;
        runs += 1;
        std::thread::sleep(Duration::from_millis(10));
    }
    println!("level loaded after {runs} runs");

    // The enemies the level asked for are now in the world.
    let mut enemies = 0;
    let mut query = Query::<&Enemy>::new(&world);
    while query.next()?.is_some() { enemies += 1; }
    println!("{enemies} enemies spawned");
    assert_eq!(enemies, 3);

    Ok(())
}
