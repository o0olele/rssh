#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct PaneId(pub u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SplitAxis {
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Direction {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SplitBranch {
    First,
    Second,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SplitNode {
    Leaf(PaneId),
    Split {
        axis: SplitAxis,
        ratio: f32,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
}

impl SplitNode {
    pub(crate) fn panes(&self) -> Vec<PaneId> {
        let mut panes = Vec::new();
        self.visit(PaneBounds::UNIT, &mut |pane, _| panes.push(pane));
        panes
    }

    pub(crate) fn contains(&self, pane: PaneId) -> bool {
        match self {
            Self::Leaf(id) => *id == pane,
            Self::Split { first, second, .. } => first.contains(pane) || second.contains(pane),
        }
    }

    pub(crate) fn first_pane(&self) -> PaneId {
        match self {
            Self::Leaf(id) => *id,
            Self::Split { first, .. } => first.first_pane(),
        }
    }

    fn split(&mut self, pane: PaneId, axis: SplitAxis, new: PaneId) -> bool {
        match self {
            Self::Leaf(id) if *id == pane => {
                *self = Self::Split {
                    axis,
                    ratio: 0.5,
                    first: Box::new(Self::Leaf(pane)),
                    second: Box::new(Self::Leaf(new)),
                };
                true
            }
            Self::Leaf(_) => false,
            Self::Split { first, second, .. } => {
                first.split(pane, axis, new) || second.split(pane, axis, new)
            }
        }
    }

    fn remove_descendant(&mut self, pane: PaneId) -> Option<PaneId> {
        let Self::Split { first, second, .. } = self else {
            return None;
        };
        let sibling = if matches!(first.as_ref(), Self::Leaf(id) if *id == pane) {
            second
        } else if matches!(second.as_ref(), Self::Leaf(id) if *id == pane) {
            first
        } else {
            return first
                .remove_descendant(pane)
                .or_else(|| second.remove_descendant(pane));
        };
        *self = std::mem::replace(sibling.as_mut(), Self::Leaf(pane));
        Some(self.first_pane())
    }

    fn visit(&self, bounds: PaneBounds, visitor: &mut impl FnMut(PaneId, PaneBounds)) {
        match self {
            Self::Leaf(id) => visitor(*id, bounds),
            Self::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let (first_bounds, second_bounds) = bounds.split(*axis, *ratio);
                first.visit(first_bounds, visitor);
                second.visit(second_bounds, visitor);
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct WorkspaceTab {
    pub root: SplitNode,
    pub active: PaneId,
}

impl WorkspaceTab {
    pub(crate) fn new(pane: PaneId) -> Self {
        Self {
            root: SplitNode::Leaf(pane),
            active: pane,
        }
    }

    pub(crate) fn split(&mut self, axis: SplitAxis, new: PaneId) -> bool {
        if self.root.contains(new) || !self.root.split(self.active, axis, new) {
            return false;
        }
        self.active = new;
        true
    }

    /// Returns true when the closing pane is the final leaf and the caller must drop this tab.
    pub(crate) fn close(&mut self, pane: PaneId) -> bool {
        if matches!(self.root, SplitNode::Leaf(id) if id == pane) {
            return true;
        }
        if let Some(sibling) = self.root.remove_descendant(pane)
            && self.active == pane
        {
            self.active = sibling;
        }
        false
    }

    pub(crate) fn focus_pane(&mut self, pane: PaneId) -> bool {
        if pane == self.active || !self.root.contains(pane) {
            return false;
        }
        self.active = pane;
        true
    }

    pub(crate) fn focus(&mut self, direction: Direction) -> bool {
        let mut candidates = Vec::new();
        self.root.visit(PaneBounds::UNIT, &mut |id, bounds| {
            candidates.push((id, bounds));
        });
        let Some((_, origin)) = candidates.iter().find(|(id, _)| *id == self.active) else {
            return false;
        };
        let nearest = candidates
            .iter()
            .filter(|(id, _)| *id != self.active)
            .filter_map(|(id, bounds)| origin.direction_to(*bounds, direction).map(|s| (*id, s)))
            .min_by(|(_, a), (_, b)| {
                a.0.cmp(&b.0)
                    .then(a.1.total_cmp(&b.1))
                    .then(a.2.total_cmp(&b.2))
                    .then(a.3.total_cmp(&b.3))
            });
        nearest.is_some_and(|(pane, _)| self.focus_pane(pane))
    }

    pub(crate) fn set_ratio(&mut self, path: &[SplitBranch], ratio: f32) -> bool {
        if !ratio.is_finite() {
            return false;
        }
        let mut node = &mut self.root;
        for branch in path {
            let SplitNode::Split { first, second, .. } = node else {
                return false;
            };
            node = match branch {
                SplitBranch::First => first,
                SplitBranch::Second => second,
            };
        }
        let SplitNode::Split { ratio: current, .. } = node else {
            return false;
        };
        let ratio = ratio.clamp(0.1, 0.9);
        if *current == ratio {
            return false;
        }
        *current = ratio;
        true
    }
}

#[derive(Clone, Copy)]
struct PaneBounds {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl PaneBounds {
    const UNIT: Self = Self {
        left: 0.,
        top: 0.,
        right: 1.,
        bottom: 1.,
    };

    fn split(self, axis: SplitAxis, ratio: f32) -> (Self, Self) {
        match axis {
            SplitAxis::Horizontal => {
                let x = self.left + (self.right - self.left) * ratio;
                (Self { right: x, ..self }, Self { left: x, ..self })
            }
            SplitAxis::Vertical => {
                let y = self.top + (self.bottom - self.top) * ratio;
                (Self { bottom: y, ..self }, Self { top: y, ..self })
            }
        }
    }

    fn direction_to(self, other: Self, direction: Direction) -> Option<(bool, f32, f32, f32)> {
        let (distance, span, other_span) = match direction {
            Direction::Left => (
                self.left - other.right,
                (self.top, self.bottom),
                (other.top, other.bottom),
            ),
            Direction::Right => (
                other.left - self.right,
                (self.top, self.bottom),
                (other.top, other.bottom),
            ),
            Direction::Up => (
                self.top - other.bottom,
                (self.left, self.right),
                (other.left, other.right),
            ),
            Direction::Down => (
                other.top - self.bottom,
                (self.left, self.right),
                (other.left, other.right),
            ),
        };
        if distance < 0. {
            return None;
        }
        let separation = span.0.max(other_span.0) - span.1.min(other_span.1);
        let center = (span.0 + span.1 - other_span.0 - other_span.1).abs();
        Some((separation >= 0., separation.max(0.), distance, center))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_only_the_active_leaf_and_activates_the_new_pane() {
        let mut tab = WorkspaceTab::new(PaneId(1));
        assert!(tab.split(SplitAxis::Horizontal, PaneId(2)));
        assert!(tab.split(SplitAxis::Vertical, PaneId(3)));
        assert!(!tab.split(SplitAxis::Horizontal, PaneId(1)));
        assert_eq!(tab.active, PaneId(3));
        assert_eq!(tab.root.panes(), [PaneId(1), PaneId(2), PaneId(3)]);
        assert_eq!(
            tab.root,
            SplitNode::Split {
                axis: SplitAxis::Horizontal,
                ratio: 0.5,
                first: Box::new(SplitNode::Leaf(PaneId(1))),
                second: Box::new(SplitNode::Split {
                    axis: SplitAxis::Vertical,
                    ratio: 0.5,
                    first: Box::new(SplitNode::Leaf(PaneId(2))),
                    second: Box::new(SplitNode::Leaf(PaneId(3))),
                }),
            }
        );
    }

    #[test]
    fn closing_promotes_a_sibling_subtree_and_preserves_other_focus() {
        let mut tab = WorkspaceTab::new(PaneId(1));
        tab.split(SplitAxis::Horizontal, PaneId(2));
        tab.split(SplitAxis::Vertical, PaneId(3));
        assert!(!tab.close(PaneId(1)));
        assert_eq!(tab.active, PaneId(3));
        assert!(matches!(
            tab.root,
            SplitNode::Split {
                axis: SplitAxis::Vertical,
                ..
            }
        ));
        assert!(!tab.close(PaneId(3)));
        assert_eq!(tab.root, SplitNode::Leaf(PaneId(2)));
        assert_eq!(tab.active, PaneId(2));
        assert!(tab.close(PaneId(2)));
    }

    #[test]
    fn navigation_selects_the_spatial_neighbor_in_an_asymmetric_tree() {
        let mut tab = WorkspaceTab::new(PaneId(1));
        tab.split(SplitAxis::Horizontal, PaneId(2));
        tab.split(SplitAxis::Vertical, PaneId(3));
        tab.focus_pane(PaneId(1));
        tab.split(SplitAxis::Vertical, PaneId(4));
        assert!(tab.set_ratio(&[SplitBranch::First], 0.35));
        assert!(tab.set_ratio(&[SplitBranch::Second], 0.55));
        assert!(tab.focus(Direction::Right));
        assert_eq!(tab.active, PaneId(3));
        assert!(!tab.focus(Direction::Right));
        assert!(tab.focus(Direction::Up));
        assert_eq!(tab.active, PaneId(2));
        assert!(tab.focus(Direction::Left));
        assert_eq!(tab.active, PaneId(1));
        assert!(tab.focus(Direction::Down));
        assert_eq!(tab.active, PaneId(4));
    }

    #[test]
    fn resize_targets_a_split_and_rejects_invalid_ratios() {
        let mut tab = WorkspaceTab::new(PaneId(1));
        assert!(!tab.set_ratio(&[], 0.2));
        tab.split(SplitAxis::Horizontal, PaneId(2));
        assert!(!tab.set_ratio(&[], f32::NAN));
        assert!(!tab.set_ratio(&[SplitBranch::First], 0.8));
        assert!(tab.set_ratio(&[], 0.99));
        assert!(matches!(tab.root, SplitNode::Split { ratio: 0.9, .. }));
    }
}
