//! Compute the least set containing all entry points and closed under imports.
//! Unlike service dependencies, code imports can form cycles.
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg(verus_keep_ghost)]
verus! {
pub open spec fn valid(roots: Seq<bool>, edges: Seq<Vec<usize>>) -> bool {
    roots.len() == edges.len() &&
    forall|i:int,j:int| 0 <= i < edges.len() && 0 <= j < edges[i]@.len()
        ==> (#[trigger] edges[i]@[j]) < edges.len()
}

pub open spec fn closed(roots: Seq<bool>, edges: Seq<Vec<usize>>, marks: Seq<bool>) -> bool {
    &&& marks.len() == roots.len()
    &&& forall|i:int| 0 <= i < roots.len() && roots[i] ==> marks[i]
    &&& forall|i:int, j:int| 0 <= i < edges.len() && marks[i] &&
        0 <= j < edges[i]@.len() ==> marks[edges[i]@[j] as int]
}

pub open spec fn required(roots: Seq<bool>, edges: Seq<Vec<usize>>, i:int) -> bool {
    forall|set:Seq<bool>| #[trigger] closed(roots,edges,set) ==> set[i]
}

pub open spec fn exact(roots: Seq<bool>, edges: Seq<Vec<usize>>, marks: Seq<bool>) -> bool {
    closed(roots,edges,marks) && forall|i:int| 0 <= i < marks.len() &&
        marks[i] ==> required(roots,edges,i)
}

pub open spec fn distinct(q: Seq<usize>, n:nat) -> bool {
    &&& forall|i:int| 0 <= i < q.len() ==> q[i] < n
    &&& forall|i:int,j:int| 0 <= i < j < q.len() ==> q[i] != q[j]
}

proof fn enqueue(q: Seq<usize>, x: usize)
    ensures
        q.push(x).contains(x),
        forall|k:usize| q.contains(k) ==> q.push(x).contains(k),
{
    assert(q.push(x)[q.len() as int] == x);
    assert forall|k:usize| q.contains(k) implies q.push(x).contains(k) by {
        let j = choose|j:int| 0 <= j < q.len() && q[j] == k;
        assert(q.push(x)[j] == k);
    }
}

proof fn bounded(q: Seq<usize>, n:nat)
    requires distinct(q,n),
    ensures q.len() <= n,
    decreases n,
{
    if n == 0 {
        if q.len() > 0 { assert(q[0] < n); }
    } else if exists |k:int| 0 <= k < q.len() && q[k] == n-1 {
        let k = choose |k:int| 0 <= k < q.len() && q[k] == n-1;
        let tail = q.remove(k);
        assert forall|i:int| 0 <= i < tail.len() implies tail[i] < n-1 by {
            let j = if i < k { i } else {i+1};
            assert(tail[i] == q[j]);
        }
        assert forall|i:int,j:int| 0 <= i < j < tail.len() implies tail[i] != tail[j] by {
            assert(tail[i] == q[if i < k {i} else {i+1}]);
            assert(tail[j] == q[if j < k {j} else {j+1}]);
        }
        bounded(tail, (n-1) as nat);
    } else {
        bounded(q,(n-1) as nat);
    }
}

pub open spec fn frontier(roots: Seq<bool>, edges: Seq<Vec<usize>>,
                          marks: Seq<bool>, q:Seq<usize>, next:int) -> bool {
    &&& marks.len() == roots.len() == edges.len()
    &&& 0 <= next <= q.len()
    &&& distinct(q,marks.len())
    &&& forall|i:int| 0 <= i < marks.len() && roots[i] ==> marks[i]
    &&& forall|i:int| 0 <= i < q.len() ==> marks[q[i] as int]
    &&& forall|i:int| 0 <= i < marks.len() && marks[i] ==>
        q.contains(i as usize)
    &&& forall|i:int| 0 <= i < marks.len() && marks[i] ==> required(roots,edges,i)
    &&& forall|i:int,j:int| 0 <= i < next && 0 <= j < edges[q[i] as int]@.len()
        ==> marks[edges[q[i] as int]@[j] as int]
}
}

#[cfg_attr(verus_keep_ghost, verus_spec(result =>
    ensures
        valid(roots@,edges@) ==> result.is_some(),
        result.is_some() ==> exact(roots@,edges@,result.unwrap()@),
))]
pub(crate) fn reachable(roots: &[bool], edges: &[Vec<usize>]) -> Option<Vec<bool>> {
    if roots.len() != edges.len() {
        return None;
    }
    let mut marks = Vec::with_capacity(roots.len());
    let mut queue = Vec::new();
    let mut i = 0;
    #[cfg_attr(verus_keep_ghost, verus_spec(
        invariant
            i <= roots.len(), roots.len() == edges.len(),
            marks.len() == i, queue.len() <= i,
            distinct(queue@,i as nat),
            forall|k:int| 0 <= k < i ==> marks@[k] == roots@[k],
            forall|k:int| 0 <= k < queue.len() ==> marks@[queue@[k] as int],
            forall|k:int| 0 <= k < i && marks@[k] ==> queue@.contains(k as usize),
        decreases roots.len() - i,
    ))]
    while i < roots.len() {
        marks.push(roots[i]);
        if roots[i] {
            #[cfg(verus_keep_ghost)]
            proof! { enqueue(queue@, i); }
            queue.push(i);
        }
        i += 1;
    }
    let mut next = 0usize;
    #[cfg_attr(verus_keep_ghost, verus_spec(
        invariant
            frontier(roots@,edges@,marks@,queue@,next as int),
            queue.len() <= roots.len(),
        decreases roots.len() - next,
    ))]
    while next < queue.len() {
        let index = queue[next];
        let row = &edges[index];
        let mut j = 0usize;
        #[cfg_attr(verus_keep_ghost, verus_spec(
            invariant
                frontier(roots@,edges@,marks@,queue@,next as int),
                next < queue.len(), queue@[next as int] == index,
                row == &edges@[index as int],
                j <= row.len(),
                forall|k:int| 0 <= k < j ==> row@[k] < marks.len() && marks@[row@[k] as int],
            decreases row.len() - j,
        ))]
        while j < row.len() {
            let dependency = row[j];
            if dependency >= marks.len() {
                return None;
            }
            if !marks[dependency] {
                #[cfg(verus_keep_ghost)]
                proof! {
                    assert(marks@[index as int]);
                    assert(required(roots@,edges@,index as int));
                    assert forall|set:Seq<bool>| #[trigger] closed(roots@,edges@,set)
                        implies set[dependency as int] by {
                        assert(set[index as int]);
                        assert(edges@[index as int]@[j as int] == dependency);
                    }
                }
                #[cfg(verus_keep_ghost)]
                proof! { enqueue(queue@, dependency); }
                marks[dependency] = true;
                queue.push(dependency);
            }
            j += 1;
        }
        #[cfg(verus_keep_ghost)]
        proof! { bounded(queue@, roots@.len()); }
        next += 1;
    }
    Some(marks)
}
