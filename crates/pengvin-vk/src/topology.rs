use std::fmt;
use std::sync::OnceLock;

use pengvin_linux::cpu::{self, CpuSet, Placement, Why};
use pengvin_linux::thread::Class;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Affinity {
    #[default]
    Split,
    All,
    Balanced,
}

pengvin_core::choices!(Affinity {
    Affinity::Split => "Split",
    Affinity::All => "All cores",
    Affinity::Balanced => "Balanced (two 4-core L3 groups)",
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub affinity: Affinity,
    pub why: Why,
    pub sim: Option<CpuSet>,
    pub sim_groups: Option<[CpuSet; 2]>,
    pub render: Option<CpuSet>,
    pub feed: Option<CpuSet>,
    pub workers: Option<CpuSet>,
}

impl Plan {
    pub fn from(affinity: Affinity, placement: &Placement) -> Plan {
        let sides = matches!(placement.why, Why::Domains { .. } | Why::Domain(_));
        let sim = sides.then_some(placement.sim);
        let workers = placement.partitioned().then_some(placement.workers);
        let apart = matches!(placement.why, Why::Domains { .. });
        let (sim, render, feed, workers) = match affinity {
            Affinity::Split => {
                let render = sides.then_some(placement.render);
                (sim, render, if apart { render } else { workers }, workers)
            }
            Affinity::All | Affinity::Balanced => (None, None, None, None),
        };
        Plan {
            affinity,
            why: placement.why,
            sim,
            sim_groups: None,
            render,
            feed,
            workers,
        }
    }

    /// Opt in only on exactly two complete, disjoint 4c/8t, 8 MiB L3 domains.
    /// All other hosts keep the same unrestricted policy as `All`.
    fn balance(&mut self, host: &cpu::Topology, placement: &Placement, inherited: &CpuSet) {
        if self.affinity != Affinity::Balanced || placement.all() != host.online() {
            return;
        }
        let Some(groups) = balanced_groups(host, inherited) else {
            return;
        };
        // Let render and host work use all permitted CPUs; only the title's exact
        // simulation-worker requests will be redistributed by the HLE.
        let all = groups[0].or(&groups[1]);
        self.sim = Some(all);
        self.sim_groups = Some(groups);
        self.render = Some(all);
        // Leave feed/workers unpinned and preserve All's DirectStorage budget.
    }

    fn split_small_caches(&mut self, host: &cpu::Topology, placement: &Placement) {
        use crate::settings::{Card, settings};
        if self.affinity != Affinity::Split || self.why != Why::TooSmall || host.l3.len() != 4 {
            return;
        }
        let all = placement.all();
        if all != host.online() || host.cpus.iter().any(|cpu| cpu.siblings.len() != 2) {
            return;
        }
        let mut seen = CpuSet::new();
        for domain in &host.l3 {
            let set = domain.cpus;
            if domain.size != 16 << 20 || set.len() != 6 || host.cores_in(&set) != 3 || !seen.and(&set).is_empty() {
                return;
            }
            seen = seen.or(&set);
        }
        if seen != all || !Card::for_defaults(settings().card).is_some_and(|gpu| {
            gpu.vendor == 0x1002 && gpu.device_id() == Some(0x744c)
        }) {
            return;
        }
        let groups = [host.l3[0].cpus, host.l3[1].cpus];
        let sim = groups[0].or(&groups[1]);
        self.sim_groups = Some(groups);
        self.sim = Some(sim);
        self.render = Some(all.without(&sim));
    }

    pub fn ours(&self, class: Option<Class>) -> Option<CpuSet> {
        match class {
            Some(Class::Present) => self.feed,
            _ => self.workers,
        }
    }
}

fn balanced_groups(host: &cpu::Topology, inherited: &CpuSet) -> Option<[CpuSet; 2]> {
    let all = host.online();
    if all != *inherited || all.len() != 16 || host.cpus.len() != 16 || host.l3.len() != 2
        || host.cpus.iter().any(|c| c.id >= usize::BITS as usize || c.kind != cpu::Kind::Only)
    {
        return None;
    }
    let mut seen = CpuSet::new();
    for (index, domain) in host.l3.iter().enumerate() {
        let set = domain.cpus;
        if domain.size != 8 << 20 || set.len() != 8 || host.cores_in(&set) != 4
            || !set.without(&all).is_empty() || !seen.and(&set).is_empty()
        {
            return None;
        }
        for logical in host.cpus.iter().filter(|c| set.contains(c.id)) {
            if logical.l3 != Some(index) || logical.siblings.len() != 2
                || !logical.siblings.contains(logical.id)
                || !logical.siblings.without(&set).is_empty()
                || !host.cpus.iter().filter(|c| logical.siblings.contains(c.id))
                    .all(|c| c.siblings == logical.siblings)
            {
                return None;
            }
        }
        seen = seen.or(&set);
    }
    if seen != all {
        return None;
    }
    let mut groups = [host.l3[0].cpus, host.l3[1].cpus];
    groups.sort_by_key(CpuSet::first);
    Some(groups)
}

impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.affinity == Affinity::Balanced {
            if let Some(groups) = self.sim_groups {
                write!(f, "Balanced (simulation worker groups {} and {}, {:?}): ", groups[0], groups[1], self.why)?;
            } else {
                return write!(f, "Balanced unavailable (requires two complete 4c/8t, 8 MiB L3 groups and unrestricted inherited affinity); using All cores (unpinned)");
            }
        } else {
            write!(f, "{:?} ({:?}): ", self.affinity, self.why)?;
        }
        let cpus = |set: Option<CpuSet>| set.map_or_else(|| "unpinned".to_string(), |set| set.to_string());
        write!(
            f,
            "the title's simulation {}, its render workers {}, our feed {}, our workers {}",
            cpus(self.sim),
            cpus(self.render),
            cpus(self.feed),
            cpus(self.workers),
        )
    }
}

pub fn plan() -> &'static Plan {
    static PLAN: OnceLock<Plan> = OnceLock::new();
    PLAN.get_or_init(|| {
        let (host, placement) = cpu::host();
        let mut plan = Plan::from(crate::settings::settings().affinity, placement);
        plan.split_small_caches(host, placement);
        if plan.affinity == Affinity::Balanced {
            plan.balance(host, placement, &cpu::allowed());
        }
        plan
    })
}

pub fn worker_cpus() -> Option<CpuSet> {
    plan().workers
}

pub fn pin_background_worker() {
    let Some(cpus) = plan().ours(pengvin_linux::thread::current_class()) else {
        return;
    };
    if let Err(e) = cpu::pin_current(&cpus) {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::warn!(error = %e, %cpus, "a thread of ours could not be pinned to its CPUs"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pengvin_linux::cpu::{Cpu, Kind, L3, Topology};

    fn set(text: &str) -> CpuSet {
        CpuSet::parse_list(text).unwrap()
    }

    fn dual_ccx() -> Topology {
        let groups = [set("0-3,8-11"), set("4-7,12-15")];
        let cpus = (0..16)
            .map(|id| Cpu {
                id,
                siblings: [id % 8, id % 8 + 8].into_iter().collect(),
                core_id: Some((id % 8) as u32),
                cluster_id: None,
                l3: Some(usize::from(id % 8 >= 4)),
                kind: Kind::Only,
                base_khz: None,
                highest_perf: None,
            })
            .collect();
        Topology {
            cpus,
            l3: groups.map(|cpus| L3 { cpus, size: 8 << 20 }).to_vec(),
        }
    }

    fn plan_on(affinity: Affinity, host: &Topology, inherited: CpuSet) -> Plan {
        let placement = cpu::place(host, &inherited);
        let mut plan = Plan::from(affinity, &placement);
        plan.balance(host, &placement, &inherited);
        plan
    }

    #[test]
    fn balanced_only_groups_title_simulation_workers() {
        let host = dual_ccx();
        let all = host.online();
        let plan = plan_on(Affinity::Balanced, &host, all);
        assert_eq!(plan.sim_groups, Some([set("0-3,8-11"), set("4-7,12-15")]));
        assert_eq!((plan.sim, plan.render, plan.feed, plan.workers), (Some(all), Some(all), None, None));
        for class in [None, Some(Class::Present), Some(Class::Io), Some(Class::Audio)] {
            assert_eq!(plan.ours(class), None);
        }
        assert!(plan.to_string().contains("simulation worker groups"));
        assert_eq!(Affinity::default(), Affinity::Split);
        let ordinary_all = plan_on(Affinity::All, &host, all);
        let split = plan_on(Affinity::Split, &host, all);
        assert_eq!((ordinary_all.sim, ordinary_all.render, ordinary_all.workers, ordinary_all.sim_groups), (None, None, None, None));
        assert_eq!((split.sim, split.render), (Some(set("0-3,8-11")), Some(set("4-7,12-15"))));
        assert_eq!(split.workers, split.render);
        assert_eq!(split.sim_groups, None);
    }

    #[test]
    fn balanced_rejects_partial_mask_and_unsupported_topologies() {
        let assert_fallback = |host: &Topology, inherited| {
            let plan = plan_on(Affinity::Balanced, host, inherited);
            assert_eq!((plan.sim, plan.render, plan.feed, plan.workers, plan.sim_groups), (None, None, None, None, None));
            assert!(plan.to_string().contains("using All cores (unpinned)"));
        };
        let host = dual_ccx();
        assert_fallback(&host, set("0-3,8-11"));
        assert_fallback(&host, set("0-14"));
        assert_fallback(&host, CpuSet::new());
        let mut one = host.clone();
        one.l3 = vec![L3 { cpus: host.online(), size: 16 << 20 }];
        assert_fallback(&one, one.online());
        let mut unequal = host.clone();
        unequal.l3[1].size = 16 << 20;
        assert_fallback(&unequal, unequal.online());
        let mut overlap = host.clone();
        overlap.l3[1].cpus = set("3-6,11-14");
        assert_fallback(&overlap, overlap.online());
        let mut uneven = host.clone();
        uneven.l3[0].cpus = set("0-2,8-10");
        uneven.l3[1].cpus = set("3-7,11-15");
        assert_fallback(&uneven, uneven.online());
        let mut large_ids = host.clone();
        for logical in &mut large_ids.cpus {
            logical.id += 64;
            logical.siblings = logical.siblings.iter().map(|id| id + 64).collect();
        }
        for domain in &mut large_ids.l3 {
            domain.cpus = domain.cpus.iter().map(|id| id + 64).collect();
        }
        assert_fallback(&large_ids, large_ids.online());
        let mut hybrid = host.clone();
        hybrid.cpus[0].kind = Kind::Efficiency;
        assert_fallback(&hybrid, hybrid.online());
        let mut missing_l3 = host.clone();
        missing_l3.cpus[0].l3 = None;
        assert_fallback(&missing_l3, missing_l3.online());
        let mut no_smt = host.clone();
        no_smt.cpus[0].siblings = set("0");
        assert_fallback(&no_smt, no_smt.online());
        let mut bad_pair = host.clone();
        bad_pair.cpus[0].siblings = set("0,4");
        assert_fallback(&bad_pair, bad_pair.online());
    }

    #[test]
    fn sparse_logical_cpu_ids_do_not_use_assumed_numbering() {
        let mut host = dual_ccx();
        for logical in &mut host.cpus {
            logical.id = 2 * logical.id + 1;
            logical.siblings = logical.siblings.iter().map(|id| 2 * id + 1).collect();
        }
        for domain in &mut host.l3 {
            domain.cpus = domain.cpus.iter().map(|id| 2 * id + 1).collect();
        }
        let all = host.online();
        let plan = plan_on(Affinity::Balanced, &host, all);
        assert_eq!(plan.sim_groups, Some([host.l3[0].cpus, host.l3[1].cpus]));
        assert_eq!((plan.sim, plan.render), (Some(all), Some(all)));
    }

    #[test]
    fn groups_are_ordered_by_actual_logical_cpu_ids() {
        let mut host = dual_ccx();
        host.l3.swap(0, 1);
        for logical in &mut host.cpus {
            logical.l3 = logical.l3.map(|index| 1 - index);
        }
        assert_eq!(
            plan_on(Affinity::Balanced, &host, host.online()).sim_groups,
            Some([set("0-3,8-11"), set("4-7,12-15")])
        );
    }
}
