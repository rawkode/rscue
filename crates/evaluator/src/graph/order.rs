//! Stable ordering of field chains contributed by multiple CUE files.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use smallvec::SmallVec;

pub(crate) type Edges = SmallVec<[usize; 2]>;
type Members = SmallVec<[usize; 1]>;

pub(super) fn sort<'a>(edges: &[Edges], name: impl Fn(usize) -> &'a str) -> Vec<usize> {
    // The common case needs only the incoming counts and the ready queue.
    if let Some(order) = topological(edges, &name) {
        return order;
    }

    // Inconsistent declarations are allowed. Collapse each cycle into
    // one unit and compare its sorted field names like Go CUE's toposort.
    let (mut groups, owner) = components(edges);
    if let [group] = groups.as_mut_slice() {
        group.sort_by_key(|&field| name(field));
        return std::mem::take(group).into_vec();
    }
    let mut outgoing = vec![Edges::new(); groups.len()];
    for (from, targets) in edges.iter().enumerate() {
        for &to in targets {
            if owner[from] != owner[to] {
                outgoing[owner[from]].push(owner[to]);
            }
        }
    }
    for group in &mut groups {
        group.sort_by_key(|&field| name(field));
    }
    let order = topological(&outgoing, |id| {
        groups[id]
            .iter()
            .map(|&field| name(field))
            .collect::<SmallVec<[&str; 1]>>()
    })
    .expect("condensing strongly connected components produces an acyclic graph");
    let mut fields = Vec::with_capacity(edges.len());
    for id in order {
        fields.extend_from_slice(&groups[id]);
    }
    fields
}

pub(crate) fn topological<K: Ord>(edges: &[Edges], key: impl Fn(usize) -> K) -> Option<Vec<usize>> {
    // Count parallel edges on both passes. Searching for duplicates at
    // insertion time would make a high fan-out vertex quadratic.
    let mut incoming = vec![0usize; edges.len()];
    for &target in edges.iter().flatten() {
        incoming[target] += 1;
    }
    let mut ready = BinaryHeap::new();
    for (field, &count) in incoming.iter().enumerate() {
        if count == 0 {
            ready.push(Reverse((key(field), field)));
        }
    }
    if ready.is_empty() && !edges.is_empty() {
        return None;
    }
    let mut ordered = Vec::with_capacity(edges.len());
    while let Some(Reverse((_, field))) = ready.pop() {
        ordered.push(field);
        for &target in &edges[field] {
            incoming[target] -= 1;
            if incoming[target] == 0 {
                ready.push(Reverse((key(target), target)));
            }
        }
    }
    (ordered.len() == edges.len()).then_some(ordered)
}

/// Iterative Tarjan search. A long source file can introduce hundreds of
/// thousands of consecutive edges even if the value has no nested fields.
fn components(edges: &[Edges]) -> (Vec<Members>, Vec<usize>) {
    const UNSET: usize = usize::MAX;
    let n = edges.len();
    let mut discovered = vec![UNSET; n];
    let mut low = vec![0; n];
    let mut owner = vec![UNSET; n];
    let mut groups = Vec::new();
    let mut active = Vec::new();
    let mut frames = Vec::new();
    let mut serial = 0;
    for start in 0..n {
        if discovered[start] != UNSET {
            continue;
        }
        frames.push((start, 0));
        while let Some((node, cursor)) = frames.last_mut() {
            let v = *node;
            if *cursor == 0 {
                discovered[v] = serial;
                low[v] = serial;
                serial += 1;
                active.push(v);
            }
            if let Some(&next) = edges[v].get(*cursor) {
                *cursor += 1;
                if discovered[next] == UNSET {
                    frames.push((next, 0));
                } else if owner[next] == UNSET {
                    low[v] = low[v].min(discovered[next]);
                }
                continue;
            }
            frames.pop();
            if let Some(&(parent, _)) = frames.last() {
                low[parent] = low[parent].min(low[v]);
            }
            if low[v] == discovered[v] {
                let mut group = Members::new();
                while let Some(field) = active.pop() {
                    owner[field] = groups.len();
                    group.push(field);
                    if field == v {
                        break;
                    }
                }
                groups.push(group);
            }
        }
    }
    (groups, owner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strongly_connected_fields_stay_together_between_dependencies() {
        // The duplicate edge and the two distinct edges into the same
        // component must not delay or prematurely emit the dependent field.
        let edges = [
            Edges::from_slice(&[1, 1, 2]),
            Edges::from_slice(&[2, 4]),
            Edges::from_slice(&[1, 4]),
            Edges::new(),
            Edges::new(),
        ];
        let labels = ["b", "d", "a", "c", "z"];
        assert_eq!(sort(&edges, |i| labels[i]), [0, 2, 1, 3, 4]);
    }

    #[test]
    fn wide_chains_and_cycles_need_no_native_recursion() {
        const N: usize = 125_000;
        let mut edges = vec![Edges::new(); N];
        for (i, outgoing) in edges.iter_mut().take(N - 1).enumerate() {
            outgoing.push(i + 1);
        }
        assert!(sort(&edges, |_| "x").into_iter().eq(0..N));
        edges[N - 1].push(0);
        assert!(sort(&edges, |_| "x").into_iter().eq((0..N).rev()));
    }
}
