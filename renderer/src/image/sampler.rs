//! A shader `images` entry's texture, held per shader and sampler name across a switch of file
//! (ADR-0430): the new file decodes on a worker while the old one stays bound.

use std::collections::HashSet;
use std::path::Path;

use femtovg::renderer::OpenGl;
use femtovg::{Canvas, ImageId};

use super::{CacheKey, Entry, ImageCache, ImageRequest, Load};
use crate::layout::paint::SamplerOwner;
use crate::layout::scene::{NodeId, ResolvedNode};

/// The slot a sampler last bound, ready or failed, and the one its list names now.
pub(super) struct Held {
    shown: CacheKey,
    wanted: CacheKey,
}

/// Each shader's samplers by name: at most eight, so a scan beats a key allocated per draw.
pub(super) type Holds = rustc_hash::FxHashMap<SamplerOwner, Vec<(String, Held)>>;

impl ImageCache {
    /// The texture sampler `name` of `owner` binds: `path`'s once decoded; while it decodes, the one
    /// this sampler last bound; `None`, which samples blank, before either and when `path` fails.
    pub(crate) fn sampler(
        &mut self,
        canvas: &mut Canvas<OpenGl>,
        owner: SamplerOwner,
        name: &str,
        path: &Path,
    ) -> Option<ImageId> {
        let request = ImageRequest::sampler(path);
        let exact = self.image(canvas, &request, Load::Background);
        let wanted = self.key_for(&request);
        let settled = self.entries.get(&wanted).is_some_and(|entry| !entry.decode_pending());
        // Turned away by a full pipeline with no slot recorded: only a draw asks again, and a
        // sampler draw repaints for a landing, not for the paint `deferred` owes.
        if !self.entries.contains_key(&wanted) && !self.refused.iter().any(|file| file == path) {
            self.refused.push(path.to_path_buf());
        }
        let held = self.held.get_mut(&owner).and_then(|names| names.iter_mut().find(|(at, _)| at == name));
        if settled {
            match held {
                Some((_, held)) => {
                    if held.wanted != wanted {
                        held.wanted = wanted.clone();
                    }
                    if held.shown != wanted {
                        held.shown = wanted;
                    }
                }
                None => {
                    self.held.entry(owner).or_default().push((name.to_owned(), Held { shown: wanted.clone(), wanted }))
                }
            }
            return exact;
        }
        let (_, held) = held?;
        if held.wanted != wanted {
            held.wanted = wanted;
        }
        let shown = held.shown.clone();
        self.showing(canvas, &shown, None)
    }

    /// Sampler files refused since the last call, for the surface that just painted to draw again
    /// on the paint its `deferred` owes.
    pub fn take_refused(&mut self) -> Vec<std::path::PathBuf> {
        std::mem::take(&mut self.refused)
    }

    /// Whether a sampler binds `key`, which the capacity bound must not evict.
    pub(super) fn holds(&self, key: &CacheKey) -> bool {
        self.held.values().flatten().any(|(_, held)| held.shown == *key)
    }

    /// For `trim`: forgets samplers whose file no list names, the node gone or its file switched, and
    /// returns what the rest show while their file decodes, which must outlive the decode.
    pub(super) fn held_while_pending(&mut self, asked: &HashSet<CacheKey>) -> Vec<CacheKey> {
        self.held.values_mut().for_each(|names| names.retain(|(_, held)| asked.contains(&held.wanted)));
        self.held.retain(|_, names| !names.is_empty());
        let pending = |key: &CacheKey| self.entries.get(key).is_none_or(Entry::decode_pending);
        let held = self.held.values().flatten().map(|(_, held)| held);
        held.filter(|held| pending(&held.wanted)).map(|held| held.shown.clone()).collect()
    }

    /// Forgets the samplers of nodes in no tree, after a pass, whatever the budget: `trim` only
    /// prunes when it walks.
    pub(super) fn forget_removed_samplers<'a>(&mut self, trees: impl Iterator<Item = &'a ResolvedNode>) {
        fn walk(node: &ResolvedNode, live: &mut HashSet<NodeId>) {
            live.insert(node.id);
            node.children.iter().for_each(|child| walk(child, live));
        }
        if self.held.is_empty() {
            return;
        }
        let mut live = HashSet::new();
        trees.for_each(|tree| walk(tree, &mut live));
        self.held.retain(|(node, _), _| live.contains(node));
    }

    /// A sampler slot of `path` queued and still decoding, as a draw leaves it.
    #[cfg(test)]
    pub(crate) fn pend_sampler_for_test(&mut self, path: &Path) {
        let key = self.key_for(&ImageRequest::sampler(path));
        assert!(self.admit(&key));
        self.insert(key, super::Slot::Pending);
    }

    /// A hold of `node`'s shader sampler, as a draw leaves it.
    #[cfg(test)]
    pub(crate) fn hold_for_test(&mut self, node: NodeId) {
        let key = self.key_for(&ImageRequest::sampler(Path::new("/held.png")));
        let held = Held { shown: key.clone(), wanted: key };
        self.held.entry((node, crate::layout::paint::ShaderRole::Node)).or_default().push(("tex".into(), held));
    }

    #[cfg(test)]
    pub(crate) fn has_sampler_slot_for_test(&mut self, path: &Path) -> bool {
        let key = self.key_for(&ImageRequest::sampler(path));
        self.entries.contains_key(&key)
    }
}
