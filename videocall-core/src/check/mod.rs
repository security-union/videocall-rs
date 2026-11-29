/*
 * Copyright 2025 Security Union LLC
 *
 * Licensed under either of
 *
 * * Apache License, Version 2.0
 *   (http://www.apache.org/licenses/LICENSE-2.0)
 * * MIT license
 *   (http://opensource.org/licenses/MIT)
 *
 * at your option.
 *
 * Unless you explicitly state otherwise, any contribution intentionally
 * submitted for inclusion in the work by you, as defined in the Apache-2.0
 * license, shall be dual licensed as above, without any additional terms or
 * conditions.
 */

//! Exploration: the hostile [`environment`] and the small configurations
//! the tests run, each exhaustive within its budgets.
//!
//! A configuration may start from a prelude: a scripted path through the
//! same environment (each step picked by its label), so its first world is
//! reachable by construction. Budgets are then reset to the configuration's
//! own before exploring.

pub mod configurations;
pub mod environment;

use crate::model::{ClientState, Config, Effect, Event};
use crate::rules;
use correcto_core::{
    Environment, Explorer, Model, Options, Report, World, WorldInvariant, WorldTrace,
};
use environment::{client_id, environment, Arena, Budgets, Cast};
use std::collections::BTreeMap;

/// One exploration: the client's configuration, who is out there, what may
/// happen, and where it starts.
#[derive(Clone, Debug)]
pub struct Scenario {
    /// A name for reports.
    pub name: &'static str,
    /// The client's configuration.
    pub config: Config,
    /// Everyone the environment plays.
    pub cast: Cast,
    /// Budgets for the prelude (spent while scripting the start).
    pub prelude_budgets: Budgets,
    /// Labels (prefixes) of the prelude's steps, in order.
    pub prelude: Vec<String>,
    /// Budgets for the exploration itself.
    pub budgets: Budgets,
    /// Explorer limits.
    pub options: Options,
}

/// Applies the environment choice whose label starts with `label`.
///
/// # Panics
/// When no choice matches: the prelude does not describe a reachable path.
pub fn advance<M>(
    environment: &Environment<M, Arena>,
    world: &World<M, Arena>,
    label: &str,
) -> World<M, Arena>
where
    M: Model<State = ClientState, Event = Event, Effect = Effect>,
{
    let choices = (environment.choices)(&world.env, &world.machines);
    let available: Vec<String> = choices.iter().map(|choice| choice.label.clone()).collect();
    let Some(choice) = choices
        .into_iter()
        .find(|choice| choice.label.starts_with(label))
    else {
        panic!("prelude step {label:?} is not available; choices: {available:#?}");
    };
    let mut next = world.clone();
    next.env = choice.env;
    if let (Some(machine), Some(event)) = (choice.machine, choice.event) {
        if let Some(before) = world.machines.get(&machine) {
            let step = M::step(before, &event);
            next.machines.insert(machine.clone(), step.state);
            (environment.absorb)(&mut next.env, &machine, &step.effects);
        }
    }
    next
}

/// The scenario's first world: a fresh client, then the prelude.
pub fn initial_world<M>(scenario: &Scenario) -> World<M, Arena>
where
    M: Model<State = ClientState, Event = Event, Effect = Effect>,
{
    let mut machines = BTreeMap::new();
    machines.insert(client_id(), ClientState::new(scenario.config.clone()));
    let mut arena = Arena::new(
        scenario.prelude_budgets.clone(),
        &scenario.cast,
        scenario.config.limits.max_decoders,
    );
    let durations = &scenario.config.durations;
    arena.keyframe_cooldown = (
        durations.keyframe_request_ms,
        durations.keyframe_request_max_ms,
    );
    let mut world = World::new(machines, arena);
    let scripted = environment::<M>(scenario.cast.clone());
    for label in &scenario.prelude {
        world = advance(&scripted, &world, label);
    }
    world.env.budgets = scenario.budgets.clone();
    world.env.late_timers.clear();
    world.env.late_links.clear();
    world
}

/// Explores the scenario with every rule.
pub fn explore<M>(scenario: &Scenario) -> Report<M, Arena>
where
    M: Model<State = ClientState, Event = Event, Effect = Effect>,
{
    Explorer::new(environment::<M>(scenario.cast.clone()))
        .with_invariants(rules::world_invariants::<M>(&scenario.cast))
        .with_transition_invariants(rules::transition_invariants::<M>())
        .with_options(scenario.options)
        .explore(initial_world::<M>(scenario))
}

/// Explores the scenario with every rule and `extra`, rules that hold only
/// in this scenario (a liveness claim its budgets make checkable).
pub fn explore_with<M>(
    scenario: &Scenario,
    extra: Vec<WorldInvariant<M, Arena>>,
) -> Report<M, Arena>
where
    M: Model<State = ClientState, Event = Event, Effect = Effect>,
{
    let mut invariants = rules::world_invariants::<M>(&scenario.cast);
    invariants.extend(extra);
    Explorer::new(environment::<M>(scenario.cast.clone()))
        .with_invariants(invariants)
        .with_transition_invariants(rules::transition_invariants::<M>())
        .with_options(scenario.options)
        .explore(initial_world::<M>(scenario))
}

/// The shortest path in the scenario to a world where `situation` holds, if
/// any. Used to show a configuration really reaches what its rules are
/// about (a rule over situations never reached proves nothing), and as a
/// source of conformance traces for drivers.
pub fn witness<M>(
    scenario: &Scenario,
    situation: impl Fn(&ClientState, &Arena) -> bool + 'static,
) -> Option<WorldTrace<M, Arena>>
where
    M: Model<State = ClientState, Event = Event, Effect = Effect>,
{
    let never =
        WorldInvariant::always("situation never reached", move |world: &World<M, Arena>| {
            world
                .machines
                .get(&client_id())
                .is_none_or(|state| !situation(state, &world.env))
        });
    Explorer::new(environment::<M>(scenario.cast.clone()))
        .with_invariants(vec![never])
        .with_options(scenario.options)
        .explore(initial_world::<M>(scenario))
        .violation
        .map(|violation| violation.trace)
}

/// One line for a report: worlds, depth, exhaustive or not, verdict.
pub fn summary<M: Model>(name: &str, report: &Report<M, Arena>) -> String {
    format!(
        "{name}: {} worlds explored, max depth {}, {}, {}",
        report.worlds_explored,
        report.max_depth_reached,
        if report.exhaustive() {
            "exhaustive"
        } else {
            "NOT exhaustive"
        },
        match &report.violation {
            Some(violation) => format!("VIOLATION: {}", violation.invariant),
            None => "all rules hold".to_string(),
        }
    )
}
