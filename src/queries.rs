//! Typed queries over the entities in a world.

use std::{marker::PhantomData, sync::Arc};

use crate::*;

pub mod components;
pub mod groups;
pub mod guards;

pub use components::*;
pub use groups::*;
pub use guards::*;

/// Walks every entity holding the components in `QG`, handing out guards over them.
///
/// `QG` is a [`QueryComponent`] (`&A`, `&mut A`, `Option<&A>` or `Option<&mut A>`)
/// or a tuple of up to 8 of them.  Each entity's components are borrowed as it is handed
/// out, and stay borrowed until their guards are dropped.  `Option` terms aren't required,
/// so they resolve to `None` on entities without the component.
///
/// While a query is part way through a table, that table can't compact.
pub struct Query<QG: QueryGroup> {
    /// The tables still to walk.
    tables: Box<dyn Iterator<Item = Arc<ChunkedTable>>>,
    /// The table being walked.
    current: Option<Walk>,
    _group: PhantomData<QG>
}

/// A table a [`Query`] is inside, and where it has got to.
struct Walk {
    table: Arc<ChunkedTable>,
    plan: Plan,
    next: usize
}

impl Drop for Walk {
    fn drop(&mut self) { self.table.exit() }
}

impl <QG: QueryGroup> Query<QG> {
    /// Query every table in `world` that holds all of `QG`'s required components.
    pub fn new<W: WorldImpl + ?Sized>(world: &W) -> Self {
        Self::from_iter(world.raw_query(QG::required()))
    }

    /// Query the tables in `iter`.  Tables missing a required component make
    /// [`next`](Self::next) return an error.
    pub fn from_iter(iter: Box<dyn Iterator<Item = Arc<ChunkedTable>>>) -> Self {
        Self { tables: iter, current: None, _group: PhantomData }
    }

    /// Returns the next entity and its components, or `None` once every table is done.
    /// Blocks while other guards hold the entity's components mutably.
    ///
    /// # Errors
    ///
    /// Errors if a table is missing a required component or holds a different type
    /// under its id, or `QG` borrows a component mutably more than once.
    pub fn next(&mut self) -> anyhow::Result<Option<(EntityID, QG::Output)>> {
        loop {
            if let Some(walk) = &mut self.current {
                if let Some((id, chunk, row)) = walk.table.next_locked(&walk.plan, &mut walk.next) {
                    return Ok(Some((id, walk.table.output::<QG>(&walk.plan, chunk, row))));
                }
                self.current = None;
            }

            // move on to the next table and resolve its layout, if there are no more we are done
            let Some(table) = self.tables.next() else { return Ok(None) };
            let plan = table.plan::<QG>()?;
            table.enter_raw();
            self.current = Some(Walk { table, plan, next: 0 });
        }
    }

    /// An iterator over the remaining entities and their components, for `for` loops and
    /// iterator adapters.  Stops at the end, or at the first error [`next`](Self::next)
    /// would return, so use `next` directly when the error matters.
    pub fn iter(&mut self) -> impl Iterator<Item = (EntityID, QG::Output)> + '_ {
        std::iter::from_fn(move || self.next().ok().flatten())
    }
}

impl <QG: QueryGroup> SystemParam for Query<QG> {
    fn extract(world: &World, _exec_state: &SharedExecutionState, _system: SystemKey) -> anyhow::Result<Self> {
        Ok(Self::new(world))
    }
}

#[cfg(test)]
mod tests {
    use crate::*;
    use crate::worlds::test_support::*;

    #[test]
    fn iter_visits_every_matching_entity() {
        let world = World::default();
        world.insert(1, comps(vec![Box::new(A(1)), Box::new(B(10))]));
        world.insert(2, comps(vec![Box::new(A(2))]));
        world.insert(3, comps(vec![Box::new(B(30))]));

        let mut query = Query::<&A>::new(&world);
        let mut seen = query.iter().map(|(id, a)| (id, a.0)).collect::<Vec<_>>();
        seen.sort();
        assert_eq!(seen, [(1, 1), (2, 2)]);
    }

    #[test]
    fn iter_hands_out_mutable_guards() {
        let world = World::default();
        world.insert(1, comps(vec![Box::new(A(1)), Box::new(B(10))]));
        world.insert(2, comps(vec![Box::new(A(2)), Box::new(B(20))]));

        for (_, (mut a, b)) in Query::<(&mut A, &B)>::new(&world).iter() {
            a.0 += b.0;
        }
        assert_eq!(world.get::<&A>(1).unwrap().unwrap().0, 11);
        assert_eq!(world.get::<&A>(2).unwrap().unwrap().0, 22);
    }

    #[test]
    fn iter_resumes_where_next_left_off() {
        let world = World::default();
        for id in 1..=3 { world.insert(id, comps(vec![Box::new(A(id as u32))])); }

        let mut query = Query::<&A>::new(&world);
        let first = query.next().unwrap().map(|(id, _)| id);
        assert!(first.is_some());
        assert_eq!(query.iter().count(), 2);
        assert!(query.next().unwrap().is_none());
    }

    #[test]
    fn iter_stops_on_error() {
        let world = World::default();
        world.insert(1, comps(vec![Box::new(A(1))]));
        world.insert(2, comps(vec![Box::new(A(2))]));

        // a table without B makes next error, so iter yields nothing
        let tables_without_b = || Query::<&B>::from_iter(world.raw_query(ids(&[A::id()])));
        assert!(tables_without_b().next().is_err());
        assert_eq!(tables_without_b().iter().count(), 0);
    }
}
