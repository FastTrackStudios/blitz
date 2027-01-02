use crate::{
    BaseDocument, ElementData, Node as BlitzDomNode, NodeData, NodeId as BlitzDomNodeId, local_name,
};
use accesskit::{
    Action, Affine, Node as AccessKitNode, NodeId, Rect, Role, Toggled, TreeId, TreeInfo,
    TreeUpdate,
};
use std::collections::HashMap;
#[cfg(feature = "custom-widget")]
use std::collections::HashSet;
use style::properties::longhands::visibility;
use stylo_taffy::CopyStyleGetters;

impl BaseDocument {
    pub fn build_accessibility_tree(&self) -> TreeUpdate {
        let mut nodes = HashMap::new();
        let mut window = AccessKitNode::new(Role::Window);
        // FTS: every node's bounds are in CSS pixels from the viewport's
        // corner; the window scales them to the surface's pixels, which is
        // what a client measures the screen in.
        window.set_transform(Affine::scale(self.viewport().scale_f64()));
        let mut hidden_nodes = std::collections::HashSet::new();
        let mut labelled_by_nodes = Vec::new();
        let mut described_by_nodes = Vec::new();

        self.visit(|node_id, node| {
            if node.is_hidden_from_accessibility_tree()
                || node
                    .parent
                    .map(|p| hidden_nodes.contains(&p))
                    .unwrap_or(false)
            {
                hidden_nodes.insert(node_id);
                return;
            }
            let parent = node
                .parent
                .and_then(|parent_id| nodes.get_mut(&parent_id))
                .map(|(_, parent)| parent)
                .unwrap_or(&mut window);
            let (id, builder) = self.build_accessibility_node(node, parent);

            if node.attr(local_name!("aria-labelledby")).is_some() {
                labelled_by_nodes.push(node_id);
            }
            if node.attr(local_name!("aria-describedby")).is_some() {
                described_by_nodes.push(node_id);
            }
            nodes.insert(node_id, (id, builder));
        });

        let mut label = FlatText::default();
        for node_id in labelled_by_nodes {
            let Some(id_refs) = self.nodes[node_id].attr(local_name!("aria-labelledby")) else {
                continue;
            };
            let Some((id, mut builder)) = nodes.remove(&node_id) else {
                continue;
            };
            let mut has_target = false;
            label.clear();
            for target in self.referenced_dom_ids_to_node_ids(id_refs) {
                if !has_target {
                    builder.clear_labelled_by();
                    has_target = true;
                }
                if target == node_id || nodes.contains_key(&target) {
                    builder.push_labelled_by(NodeId(target.as_u64()));
                }
                self.nodes[target].write_text_alternative(&mut label);
                label.break_word();
            }
            if !label.text.is_empty() {
                builder.set_label(label.text.as_str());
            }
            nodes.insert(node_id, (id, builder));
        }

        for node_id in described_by_nodes {
            let Some(id_refs) = self.nodes[node_id].attr(local_name!("aria-describedby")) else {
                continue;
            };
            let Some((id, mut builder)) = nodes.remove(&node_id) else {
                continue;
            };
            for target in self.referenced_dom_ids_to_node_ids(id_refs) {
                if target == node_id || nodes.contains_key(&target) {
                    builder.push_described_by(NodeId(target.as_u64()));
                }
            }
            nodes.insert(node_id, (id, builder));
        }

        // FTS: what is hidden keeps the document's focus and is not in the
        // tree, where the focus must be.
        let focus = self
            .focus_node_id
            .and_then(|id| nodes.get(&id))
            .map_or(NodeId(u64::MAX), |(id, _)| *id);

        #[cfg(feature = "custom-widget")]
        let drawn = self.drawn_nodes(&mut nodes);
        #[cfg(not(feature = "custom-widget"))]
        let drawn = Vec::new();
        let mut nodes: Vec<_> = nodes
            .into_iter()
            .map(|(_, (id, node))| (id, node))
            .chain(drawn)
            .collect();
        nodes.push((NodeId(u64::MAX), window));
        cover_children(&mut nodes);

        let tree = TreeInfo::new(NodeId(u64::MAX));
        TreeUpdate {
            tree_id: TreeId::ROOT,
            nodes,
            tree: Some(tree),
            focus,
        }
    }

    /// FTS: the children every shown custom widget says it draws
    /// ([`crate::Widget::accessible_children`]), each added to its
    /// widget's node in `nodes`.
    #[cfg(feature = "custom-widget")]
    fn drawn_nodes(
        &self,
        nodes: &mut HashMap<BlitzDomNodeId, (NodeId, AccessKitNode)>,
    ) -> Vec<(NodeId, AccessKitNode)> {
        let mut drawn = Vec::new();
        for &widget in &self.custom_widget_nodes {
            let Some((_, widget_node)) = nodes.get_mut(&widget) else {
                continue; // hidden, or not in the tree
            };
            let Some(children) = self.accessible_children_of(widget) else {
                continue;
            };
            drawn.extend(drawn_child_nodes(widget, &children, widget_node));
        }
        drawn
    }

    /// FTS: what the widget at `widget` draws, its bounds moved from the
    /// widget's corner to the viewport's.
    #[cfg(feature = "custom-widget")]
    fn accessible_children_of(&self, widget: BlitzDomNodeId) -> Option<Vec<AccessibleChild>> {
        let origin = self.get_client_bounding_rect(widget)?;
        let data = self
            .get_node(widget)?
            .element_data()?
            .custom_widget_data()?;
        let mut children = data.widget.accessible_children();
        for child in &mut children {
            child.bounds.x += origin.x;
            child.bounds.y += origin.y;
        }
        keys_apart(&mut children);
        Some(children)
    }

    /// FTS: what an accessibility client's node id points at, for acting
    /// on it: an element of the document, or something a custom widget
    /// draws. `None` when it is gone.
    pub fn accessibility_target(&self, id: NodeId) -> Option<AccessibilityTarget> {
        if id.0 & DRAWN_BIT == 0 {
            let node = BlitzDomNodeId::from_u64(id.0);
            return self
                .get_node(node)
                .map(|_| AccessibilityTarget::Element(node));
        }
        self.drawn_target(id)
    }

    #[cfg(not(feature = "custom-widget"))]
    fn drawn_target(&self, _id: NodeId) -> Option<AccessibilityTarget> {
        None
    }

    #[cfg(feature = "custom-widget")]
    fn drawn_target(&self, id: NodeId) -> Option<AccessibilityTarget> {
        self.custom_widget_nodes.iter().find_map(|&widget| {
            let children = self.accessible_children_of(widget)?;
            let child = children
                .into_iter()
                .find(|child| drawn_child_id(widget, child.key) == id)?;
            Some(AccessibilityTarget::Drawn {
                widget,
                bounds: child.bounds,
            })
        })
    }

    fn referenced_dom_ids_to_node_ids<'a>(
        &'a self,
        nodes_reference: &'a str,
    ) -> impl Iterator<Item = BlitzDomNodeId> + 'a {
        nodes_reference
            .split_ascii_whitespace()
            .filter_map(|dom_id| self.nodes_to_id.get(dom_id)?.first().copied())
    }

    fn build_accessibility_node(
        &self,
        node: &BlitzDomNode,
        parent: &mut AccessKitNode,
    ) -> (NodeId, AccessKitNode) {
        let id = NodeId(node.id.as_u64());

        let mut builder = AccessKitNode::default();
        if node.parent.is_none() {
            builder.set_role(Role::Window)
        } else if let Some(element_data) = node.element_data() {
            let name = element_data.name.local.to_string();
            let role_attr = element_data.attr(local_name!("role"));

            // TODO: The roles of elements with strong native semantics cannot be overridden; see
            // https://www.w3.org/TR/wai-aria-1.2/#host_general_conflict.
            let role = role_attr
                .and_then(role_from_name)
                .or_else(|| role_from_element_data(element_data))
                .unwrap_or(Role::Unknown);

            builder.set_role(role);

            // https://www.w3.org/TR/wai-aria-1.2/#tree_exclusion
            if element_data.attr(local_name!("aria-hidden")) == Some("true") {
                builder.set_hidden();
            }

            if let Some(aria_expanded) = element_data.attr(local_name!("aria-expanded"))
                && let Ok(aria_expanded) = aria_expanded.parse()
            {
                builder.set_expanded(aria_expanded);
            }

            if element_data.attr(local_name!("aria-disabled")) == Some("true") {
                builder.set_disabled();
            }

            if let Some(aria_selected) = element_data.attr(local_name!("aria-selected"))
                && let Ok(aria_selected) = aria_selected.parse()
            {
                builder.set_selected(aria_selected);
            }

            if let Some(aria_label) = element_data.attr(local_name!("aria-label")) {
                builder.set_label(aria_label);
            }
            if let Some(aria_description) = element_data.attr(local_name!("aria-description")) {
                builder.set_description(aria_description);
            }
            if let Some(aria_level) = element_data.attr(local_name!("aria-level"))
                && let Ok(aria_level) = aria_level.parse::<usize>()
                // Accesskit levels are 0-based, while ARIA levels are 1-based
                // See https://docs.rs/accesskit/latest/accesskit/struct.Node.html#method.level
                && let Some(aria_level) = aria_level.checked_sub(1)
            {
                builder.set_level(aria_level);
            } else if let Some(default_level) = default_level_for_tag(&name) {
                builder.set_level(default_level);
            } else if let Some(default_level) = default_level_for_role(role) {
                builder.set_level(default_level);
            }

            set_aria_values(element_data, &mut builder);
            if is_clickable(element_data, role) {
                builder.add_action(Action::Click);
                // FTS: a platform adapter drops every generic container,
                // actions and all: a `<div>` something listens on for a
                // press is a button to whoever reads the tree.
                if matches!(role, Role::GenericContainer | Role::Unknown) {
                    builder.set_role(Role::Button);
                }
            } else if role == Role::GenericContainer
                && element_data.attr(local_name!("aria-label")).is_some()
            {
                // A labelled group is kept, so its name is.
                builder.set_role(Role::Group);
            }
            if builder.label().is_none()
                && let Some(name) = name_from_contents_or_title(node, builder.role())
            {
                builder.set_label(name);
            }
            if node.is_focussable() {
                builder.add_action(Action::Focus);
            }
            if let Some(bounds) = self.get_client_bounding_rect(node.id) {
                builder.set_bounds(rect(AccessibleBounds {
                    x: bounds.x,
                    y: bounds.y,
                    width: bounds.width,
                    height: bounds.height,
                }));
            }

            builder.set_html_tag(name);
        } else if node.is_text_node() {
            builder.set_role(Role::TextRun);
            builder.set_value(node.text_content());
            parent.push_labelled_by(id)
        }

        parent.push_child(id);

        (id, builder)
    }
}

/// FTS: one thing a custom widget draws, as an accessibility client sees it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AccessibleChild {
    /// The child's identity inside its widget, stable from one build of
    /// the tree to the next (a note's id, not its place in a list), so a
    /// client's handle on it survives a repaint. Children with one key are
    /// told apart by their order.
    pub key: u64,
    /// The `key` of the child it sits in, or `None` for one directly in
    /// the widget.
    pub parent: Option<u64>,
    /// An ARIA role name: `"button"`, `"slider"`, `"listitem"`, `"row"`…
    pub role: &'static str,
    /// What it is called: "C4, bar 3 beat 2".
    pub label: String,
    /// Its value in words, when it has one ("-6.0 dB").
    pub value: Option<String>,
    /// Its value as a number in a range, for a slider or a meter.
    pub range: Option<AccessibleRange>,
    /// Whether it is selected, when it can be; a `switch`, `checkbox` or
    /// `radio`'s whether it is on (toggled).
    pub selected: Option<bool>,
    /// A name a tool can find it by that does not depend on layout
    /// (`track:3/item:7`), the accessibility tree's author id.
    pub name: Option<String>,
    /// Where it is drawn, in CSS pixels from the widget's top-left corner.
    pub bounds: AccessibleBounds,
}

/// FTS: a value in a range, as `aria-valuenow`, `-valuemin` and `-valuemax`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AccessibleRange {
    pub now: f64,
    pub min: f64,
    pub max: f64,
}

/// FTS: a rectangle in CSS pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AccessibleBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// FTS: what an accessibility node stands for, to act on it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AccessibilityTarget {
    /// An element of the document.
    Element(BlitzDomNodeId),
    /// Something a custom widget draws, at `bounds` (CSS pixels from the
    /// viewport's corner).
    Drawn {
        widget: BlitzDomNodeId,
        bounds: AccessibleBounds,
    },
}

/// Set on the id of everything a widget draws, never on an element's: a
/// node id's top bit is its slot version's, which would need a slot
/// reused 2^31 times.
const DRAWN_BIT: u64 = 1 << 63;

/// The id of the child `key` of `widget`: the same from one build of the
/// tree to the next while both live.
#[cfg(feature = "custom-widget")]
fn drawn_child_id(widget: BlitzDomNodeId, key: u64) -> NodeId {
    NodeId(DRAWN_BIT | (mix(widget.as_u64() ^ mix(key)) >> 1))
}

/// SplitMix64's finaliser: spreads `key`'s bits so two keys that differ in
/// one bit give unrelated ids.
#[cfg(feature = "custom-widget")]
fn mix(key: u64) -> u64 {
    let mut z = key.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Gives each child with a key an earlier one has a key of its own, made
/// from that key and how often it came before, so it is the same in every
/// build while the children's order is. Two takes stacked on one place are
/// one key to their canvas; a tree with one id twice makes every platform's
/// adapter panic.
#[cfg(feature = "custom-widget")]
fn keys_apart(children: &mut [AccessibleChild]) {
    let mut taken: HashSet<u64> = children.iter().map(|child| child.key).collect();
    if taken.len() == children.len() {
        return;
    }
    let mut count: HashMap<u64, u64> = HashMap::new();
    for child in children {
        let before = count.entry(child.key).or_default();
        if *before > 0 {
            let mut key = mix(child.key ^ mix(*before));
            while !taken.insert(key) {
                key = key.wrapping_add(1);
            }
            child.key = key;
        }
        *before += 1;
    }
}

/// Where each child's parent is in `children`, or `None` for one directly
/// in the widget: one that names no parent, one that isn't there, itself,
/// or a child that sits in it (a loop, which would hang from nothing).
#[cfg(feature = "custom-widget")]
fn parents(children: &[AccessibleChild]) -> Vec<Option<usize>> {
    let position: HashMap<u64, usize> = children
        .iter()
        .enumerate()
        .map(|(at, child)| (child.key, at))
        .collect();
    let mut parents: Vec<Option<usize>> = children
        .iter()
        .map(|child| position.get(&child.parent?).copied())
        .collect();
    for at in 0..parents.len() {
        let above = std::iter::successors(parents[at], |&up| parents[up]);
        if above.take(children.len()).any(|up| up == at) {
            parents[at] = None;
        }
    }
    parents
}

/// The nodes for what `widget` draws, each a child of its `parent`
/// among them, or else of `widget_node`.
#[cfg(feature = "custom-widget")]
fn drawn_child_nodes(
    widget: BlitzDomNodeId,
    children: &[AccessibleChild],
    widget_node: &mut AccessKitNode,
) -> Vec<(NodeId, AccessKitNode)> {
    let mut built: Vec<_> = children
        .iter()
        .map(|child| (drawn_child_id(widget, child.key), drawn_child_node(child)))
        .collect();
    for (at, parent) in parents(children).into_iter().enumerate() {
        let id = built[at].0;
        match parent {
            Some(parent) => built[parent].1.push_child(id),
            None => widget_node.push_child(id),
        }
    }
    built
}

#[cfg(feature = "custom-widget")]
fn drawn_child_node(child: &AccessibleChild) -> AccessKitNode {
    let mut node = AccessKitNode::new(role_from_name(child.role).unwrap_or(Role::GenericContainer));
    node.set_label(child.label.as_str());
    if let Some(value) = &child.value {
        node.set_value(value.as_str());
    }
    if let Some(range) = child.range {
        node.set_numeric_value(range.now);
        node.set_min_numeric_value(range.min);
        node.set_max_numeric_value(range.max);
    }
    // A switch or a toggle is on or off (toggled); anything else that can
    // be picked is selected or not.
    match (node.role(), child.selected) {
        (Role::Switch | Role::CheckBox | Role::RadioButton, Some(on)) => {
            node.set_toggled(if on { Toggled::True } else { Toggled::False })
        }
        (_, Some(selected)) => node.set_selected(selected),
        (_, None) => {}
    }
    if let Some(name) = &child.name {
        node.set_author_id(name.as_str());
    }
    node.set_bounds(rect(child.bounds));
    node.add_action(Action::Click);
    node
}

/// FTS: an element whose own box is empty takes the box its children
/// cover. A page laid out with positioned boxes leaves `<html>` and
/// `<body>` zero pixels tall; a client that skips what has no area (as an
/// automation tool skips what is off screen) then never reached anything
/// under them.
fn cover_children(nodes: &mut [(NodeId, AccessKitNode)]) {
    let at: HashMap<NodeId, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, (id, _))| (*id, i))
        .collect();
    let mut done = vec![false; nodes.len()];
    for i in 0..nodes.len() {
        covered(nodes, &at, &mut done, i);
    }
}

/// The box node `i` covers, its own or (when empty) its children's,
/// worked out once and set on it.
fn covered(
    nodes: &mut [(NodeId, AccessKitNode)],
    at: &HashMap<NodeId, usize>,
    done: &mut [bool],
    i: usize,
) -> Option<Rect> {
    let own = nodes[i].1.bounds();
    if done[i] || own.is_some_and(|r| r.area() > 0.0) || nodes[i].1.transform().is_some() {
        done[i] = true;
        return own;
    }
    done[i] = true;
    let children: Vec<usize> = nodes[i]
        .1
        .children()
        .iter()
        .filter_map(|id| at.get(id).copied())
        .collect();
    let union = children
        .into_iter()
        .filter_map(|child| covered(nodes, at, done, child))
        .filter(|r| r.area() > 0.0)
        .reduce(|a, b| a.union(b));
    if let Some(union) = union {
        nodes[i].1.set_bounds(union);
    }
    union.or(own)
}

fn rect(bounds: AccessibleBounds) -> Rect {
    Rect::new(
        bounds.x,
        bounds.y,
        bounds.x + bounds.width,
        bounds.y + bounds.height,
    )
}

/// FTS: the ARIA states and values Blitz did not read: a range's value,
/// a toggle's state, and the element's `id` as a name a tool can find it
/// by.
fn set_aria_values(element: &ElementData, node: &mut AccessKitNode) {
    let number = |name| {
        element
            .attr(name)
            .and_then(|v: &str| v.trim().parse::<f64>().ok())
    };
    if let Some(now) = number(local_name!("aria-valuenow")) {
        node.set_numeric_value(now);
    }
    if let Some(min) = number(local_name!("aria-valuemin")) {
        node.set_min_numeric_value(min);
    }
    if let Some(max) = number(local_name!("aria-valuemax")) {
        node.set_max_numeric_value(max);
    }
    if let Some(text) = element.attr(local_name!("aria-valuetext")) {
        node.set_value(text);
    }
    let toggled = element
        .attr(local_name!("aria-checked"))
        .or_else(|| element.attr(local_name!("aria-pressed")))
        .and_then(|state| match state {
            "true" => Some(Toggled::True),
            "false" => Some(Toggled::False),
            "mixed" => Some(Toggled::Mixed),
            _ => None,
        });
    if let Some(toggled) = toggled {
        node.set_toggled(toggled);
    }
    if let Some(id) = element.attr(local_name!("id")) {
        node.set_author_id(id);
    }
}

/// FTS: a name for an element with no `aria-label`: a control's own text
/// (a button's, a tab's), else its `title` (the tooltip, which an icon
/// button carries its name in), as HTML-AAM computes one.
fn name_from_contents_or_title(node: &BlitzDomNode, role: Role) -> Option<String> {
    let from_contents = matches!(
        role,
        Role::Button
            | Role::Link
            | Role::CheckBox
            | Role::RadioButton
            | Role::Switch
            | Role::Tab
            | Role::MenuItem
            | Role::MenuItemCheckBox
            | Role::MenuItemRadio
            | Role::ListBoxOption
            | Role::TreeItem
            | Role::Heading
            | Role::Cell
            | Role::GridCell
            | Role::ColumnHeader
            | Role::RowHeader
    );
    if from_contents {
        let mut text = FlatText::default();
        node.write_flat_text_content(&mut text);
        if !text.text.is_empty() {
            return Some(text.text);
        }
    }
    node.attr(local_name!("title"))
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_owned)
}

/// FTS: whether a client may click it: a control by its role, or any
/// element something listens on for a press. Dioxus marks a listener
/// with an attribute of the event's name, valued `<rust func>`.
fn is_clickable(element: &ElementData, role: Role) -> bool {
    const PRESSES: [&str; 6] = [
        "click",
        "pointerdown",
        "pointerup",
        "mousedown",
        "mouseup",
        "dblclick",
    ];
    let control = matches!(
        role,
        Role::Button
            | Role::Link
            | Role::CheckBox
            | Role::RadioButton
            | Role::Switch
            | Role::Tab
            | Role::MenuItem
            | Role::MenuItemCheckBox
            | Role::MenuItemRadio
            | Role::ListBoxOption
            | Role::TreeItem
            | Role::ComboBox
            | Role::DisclosureTriangle
    );
    control
        || element
            .attrs()
            .iter()
            .any(|attr| PRESSES.contains(&&*attr.name.local) && attr.value == "<rust func>")
}

impl BlitzDomNode {
    // https://www.w3.org/TR/wai-aria-1.2/#tree_exclusion
    fn is_hidden_from_accessibility_tree(&self) -> bool {
        self.try_stylo_element_data()
            .as_ref()
            .and_then(|s| s.get())
            .map(|s| match s.styles.get_primary() {
                // Never styled: it was made under a `display: none` parent,
                // which stylo does not style below (data, no primary style).
                None => true,
                Some(p) => {
                    p.clone_display().is_none()
                        || p.clone_visibility() == visibility::computed_value::T::Hidden
                }
            })
            .unwrap_or(false)
    }

    fn write_text_alternative(&self, out: &mut FlatText) {
        match self
            .attr(local_name!("aria-label"))
            .filter(|aria_label| !aria_label.trim_ascii().is_empty())
        {
            Some(aria_label) => out.push(aria_label),
            None => self.write_flat_text_content(out),
        }
    }

    fn write_flat_text_content(&self, out: &mut FlatText) {
        match &self.data {
            NodeData::Text(data) => out.push(&data.content),
            // FTS: a stylesheet's or a script's text is never anyone's name.
            NodeData::Element(element)
                if matches!(
                    &*element.name.local,
                    "style" | "script" | "template" | "noscript"
                ) => {}
            NodeData::Element(..) | NodeData::AnonymousBlock(..) => {
                for &child_id in &self.children {
                    self.with(child_id).write_flat_text_content(out);
                }
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct FlatText {
    text: String,
    pending_space: bool,
}

impl FlatText {
    fn push(&mut self, text: &str) {
        for (i, word) in text.split(|c: char| c.is_ascii_whitespace()).enumerate() {
            self.pending_space |= i > 0;
            if word.is_empty() {
                continue;
            }
            if self.pending_space && !self.text.is_empty() {
                self.text.push(' ');
            }
            self.pending_space = false;
            self.text.push_str(word);
        }
    }

    fn break_word(&mut self) {
        self.pending_space = true;
    }

    fn clear(&mut self) {
        self.text.clear();
        self.pending_space = false;
    }
}

fn role_from_name(name: &str) -> Option<Role> {
    match name {
        "alert" => Some(Role::Alert),
        "alertdialog" => Some(Role::AlertDialog),
        "button" => Some(Role::Button),
        "checkbox" => Some(Role::CheckBox),
        "dialog" => Some(Role::Dialog),
        "gridcell" => Some(Role::GridCell),
        "link" => Some(Role::Link),
        "log" => Some(Role::Log),
        "marquee" => Some(Role::Marquee),
        "menuitem" => Some(Role::MenuItem),
        "menuitemcheckbox" => Some(Role::MenuItemCheckBox),
        "menuitemradio" => Some(Role::MenuItemRadio),
        "option" => Some(Role::ListBoxOption),
        "progressbar" => Some(Role::ProgressIndicator),
        "radio" => Some(Role::RadioButton),
        "switch" => Some(Role::Switch),
        "scrollbar" => Some(Role::ScrollBar),
        "slider" => Some(Role::Slider),
        "spinbutton" => Some(Role::SpinButton),
        "status" => Some(Role::Status),
        "tab" => Some(Role::Tab),
        "tabpanel" => Some(Role::TabPanel),
        "textbox" => Some(Role::TextInput),
        "timer" => Some(Role::Timer),
        "tooltip" => Some(Role::Tooltip),
        "treeitem" => Some(Role::TreeItem),
        "combobox" => Some(Role::ComboBox),
        "grid" => Some(Role::Grid),
        "listbox" => Some(Role::ListBox),
        "menu" => Some(Role::Menu),
        "menubar" => Some(Role::MenuBar),
        "radiogroup" => Some(Role::RadioGroup),
        "tablist" => Some(Role::TabList),
        "tree" => Some(Role::Tree),
        "treegrid" => Some(Role::TreeGrid),
        "article" => Some(Role::Article),
        "columnheader" => Some(Role::ColumnHeader),
        "definition" => Some(Role::Definition),
        "document" => Some(Role::Document),
        "group" => Some(Role::Group),
        "heading" => Some(Role::Heading),
        "img" => Some(Role::Image),
        "list" => Some(Role::List),
        "listitem" => Some(Role::ListItem),
        "math" => Some(Role::Math),
        "note" => Some(Role::Note),
        "region" => Some(Role::Region),
        "row" => Some(Role::Row),
        "rowgroup" => Some(Role::RowGroup),
        "rowheader" => Some(Role::RowHeader),
        "toolbar" => Some(Role::Toolbar),
        "application" => Some(Role::Application),
        "banner" => Some(Role::Banner),
        "complementary" => Some(Role::Complementary),
        "contentinfo" => Some(Role::ContentInfo),
        "form" => Some(Role::Form),
        "main" => Some(Role::Main),
        "navigation" => Some(Role::Navigation),
        "search" => Some(Role::Search),
        _ => None,
    }
}

fn default_level_for_tag(name: &str) -> Option<usize> {
    // Accesskit levels are 0-based, while ARIA levels are 1-based
    // See https://docs.rs/accesskit/latest/accesskit/struct.Node.html#method.level
    match name {
        "h1" => Some(0),
        "h2" => Some(1),
        "h3" => Some(2),
        "h4" => Some(3),
        "h5" => Some(4),
        "h6" => Some(5),
        _ => None,
    }
}

fn default_level_for_role(role: Role) -> Option<usize> {
    match role {
        // ARIA specifies an implicit level of 2 for the heading role. Accesskit levels are 0-based,
        // so this turns into level 1
        Role::Heading => Some(1),
        _ => None,
    }
}

fn role_from_element_data(element_data: &ElementData) -> Option<Role> {
    // <https://www.w3.org/TR/html-aam-1.0/>
    match &*element_data.name.local {
        // Document structure
        "article" => Some(Role::Article),
        "aside" => Some(Role::Complementary),
        "footer" => Some(Role::Footer),
        "header" => Some(Role::Header),
        "main" => Some(Role::Main),
        "nav" => Some(Role::Navigation),
        "search" => Some(Role::Search),
        "section" => Some(Role::Section),
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => Some(Role::Heading),
        "p" => Some(Role::Paragraph),
        "blockquote" => Some(Role::Blockquote),
        "figure" => Some(Role::Figure),
        "figcaption" | "caption" => Some(Role::Caption),
        "hr" => Some(Role::Splitter),

        // Grouping
        "ul" | "ol" | "menu" => Some(Role::List),
        "li" => Some(Role::ListItem),
        "dl" => Some(Role::DescriptionList),
        "dt" => Some(Role::Term),
        "dd" => Some(Role::Definition),
        "dialog" => Some(Role::Dialog),
        "fieldset" => Some(Role::Group),
        "form" => Some(Role::Form),
        "div" => Some(Role::GenericContainer),

        // Tables
        "table" => Some(Role::Table),
        "thead" | "tbody" | "tfoot" => Some(Role::RowGroup),
        "tr" => Some(Role::Row),
        "td" => Some(Role::Cell),
        "th" => match element_data.attr(local_name!("scope")) {
            Some("row") | Some("rowgroup") => Some(Role::RowHeader),
            _ => Some(Role::ColumnHeader),
        },

        // Interactive
        // An <a> is only a link when it has an href.
        "a" => match element_data.attr(local_name!("href")) {
            Some(_) => Some(Role::Link),
            None => Some(Role::GenericContainer),
        },
        "button" => Some(Role::Button),
        "label" => Some(Role::Label),
        "legend" => Some(Role::Label),
        "select" => match element_data.attr(local_name!("multiple")) {
            Some(_) => Some(Role::ListBox),
            None => Some(Role::ComboBox),
        },
        "option" => Some(Role::ListBoxOption),
        "textarea" => Some(Role::MultilineTextInput),
        "progress" => Some(Role::ProgressIndicator),
        "meter" => Some(Role::Meter),
        "output" => Some(Role::Status),
        "summary" => Some(Role::DisclosureTriangle),

        // Inline semantics
        "code" => Some(Role::Code),
        "em" => Some(Role::Emphasis),
        "strong" => Some(Role::Strong),
        "mark" => Some(Role::Mark),
        "time" => Some(Role::Time),
        "img" => Some(Role::Image),
        "iframe" => Some(Role::Iframe),

        "input" => {
            let ty = element_data.attr(local_name!("type")).unwrap_or("text");
            match ty {
                "button" | "submit" | "reset" => Some(Role::Button),
                "checkbox" => Some(Role::CheckBox),
                "color" => Some(Role::ColorWell),
                "date" => Some(Role::DateInput),
                "datetime-local" => Some(Role::DateTimeInput),
                "email" => Some(Role::EmailInput),
                "number" => Some(Role::NumberInput),
                "password" => Some(Role::PasswordInput),
                "radio" => Some(Role::RadioButton),
                "range" => Some(Role::Slider),
                "search" => Some(Role::SearchInput),
                "tel" => Some(Role::PhoneNumberInput),
                "time" => Some(Role::TimeInput),
                _ => Some(Role::TextInput),
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{AccessibilityTarget, AccessibleBounds, AccessibleChild, drawn_child_id};
    use crate::{Attribute, BaseDocument, DocumentConfig, qual_name};
    use accesskit::NodeId;
    use blitz_traits::shell::{ColorScheme, Viewport};

    fn attr(name: &str, value: &str) -> Attribute {
        let name = match name {
            "style" => qual_name!("style"),
            "id" => qual_name!("id"),
            "role" => qual_name!("role"),
            "aria-valuenow" => qual_name!("aria-valuenow"),
            "aria-valuemin" => qual_name!("aria-valuemin"),
            "aria-valuemax" => qual_name!("aria-valuemax"),
            "aria-pressed" => qual_name!("aria-pressed"),
            "title" => qual_name!("title"),
            "click" => crate::QualName::new(
                None,
                crate::Namespace::from(""),
                crate::LocalName::from("click"),
            ),
            other => panic!("no name for {other}"),
        };
        Attribute {
            name,
            value: value.to_string(),
        }
    }

    /// A document of `<html><body>` with `children` in the body, laid out
    /// at 400 by 300 and twice the pixels.
    fn page(
        children: impl FnOnce(&mut crate::DocumentMutator) -> Vec<crate::NodeId>,
    ) -> BaseDocument {
        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(800, 600, 2.0, ColorScheme::Light)),
            ..Default::default()
        });
        let root_id = doc.root_node().id;
        let mut mutator = doc.mutate();
        let block = || attr("style", "display:block;margin:0");
        let html = mutator.create_element(qual_name!("html"), vec![block()]);
        let body = mutator.create_element(qual_name!("body"), vec![block()]);
        let made = children(&mut mutator);
        mutator.append_children(body, &made);
        mutator.append_children(html, &[body]);
        mutator.append_children(root_id, &[html]);
        drop(mutator);
        doc.resolve(0.0);
        doc
    }

    fn node(tree: &accesskit::TreeUpdate, id: crate::NodeId) -> &accesskit::Node {
        tree.nodes
            .iter()
            .find(|(n, _)| *n == NodeId(id.as_u64()))
            .map(|(_, node)| node)
            .expect("the element is in the tree")
    }

    /// A client finds an element by where it is drawn and what it holds:
    /// its box in CSS pixels (the window scales them), a slider's value,
    /// a toggle's state, its `id`, and a click on anything listened on.
    #[test]
    fn an_element_says_where_it_is_and_what_it_holds() {
        let mut fader = crate::NodeId::default();
        let mut mute = crate::NodeId::default();
        let doc = page(|m| {
            fader = m.create_element(
                qual_name!("div"),
                vec![
                    attr(
                        "style",
                        "display:block;margin-left:10px;width:100px;height:20px",
                    ),
                    attr("id", "fader-1"),
                    attr("role", "slider"),
                    attr("aria-valuenow", "-6"),
                    attr("aria-valuemin", "-60"),
                    attr("aria-valuemax", "6"),
                ],
            );
            mute = m.create_element(
                qual_name!("div"),
                vec![
                    attr("style", "display:block;width:30px;height:30px"),
                    attr("aria-pressed", "true"),
                    attr("click", "<rust func>"),
                    attr("title", "Mute"),
                ],
            );
            vec![fader, mute]
        });
        let tree = doc.build_accessibility_tree();
        let window = node(&tree, crate::NodeId::from_u64(u64::MAX));
        assert_eq!(window.transform(), Some(&accesskit::Affine::scale(2.0)));

        let slider = node(&tree, fader);
        assert_eq!(slider.role(), accesskit::Role::Slider);
        assert_eq!(
            slider.bounds(),
            Some(accesskit::Rect::new(10.0, 0.0, 110.0, 20.0))
        );
        assert_eq!(slider.numeric_value(), Some(-6.0));
        assert_eq!(slider.min_numeric_value(), Some(-60.0));
        assert_eq!(slider.max_numeric_value(), Some(6.0));
        assert_eq!(slider.author_id(), Some("fader-1"));
        assert!(
            !slider.supports_action(accesskit::Action::Click),
            "nothing listens on it"
        );

        let button = node(&tree, mute);
        assert_eq!(
            button.role(),
            accesskit::Role::Button,
            "a div listened on is a button, which adapters keep"
        );
        assert_eq!(button.toggled(), Some(accesskit::Toggled::True));
        assert_eq!(
            button.label(),
            Some("Mute"),
            "an icon button is named by its title"
        );
        assert!(
            button.supports_action(accesskit::Action::Click),
            "a listener makes it clickable"
        );
        assert_eq!(
            button.bounds(),
            Some(accesskit::Rect::new(0.0, 20.0, 30.0, 50.0))
        );
    }

    /// A page of positioned boxes leaves `<body>` no height; it takes the
    /// box of what it holds, so a client that skips what has no area still
    /// reaches what is in it.
    #[test]
    fn an_empty_container_covers_what_it_holds() {
        let mut panel = crate::NodeId::default();
        let doc = page(|m| {
            panel = m.create_element(
                qual_name!("div"),
                vec![attr(
                    "style",
                    "position:absolute;left:20px;top:30px;width:100px;height:40px",
                )],
            );
            vec![panel]
        });
        let body = doc.nodes[panel].parent.expect("the panel is in the body");
        let tree = doc.build_accessibility_tree();
        assert_eq!(
            node(&tree, panel).bounds(),
            Some(accesskit::Rect::new(20.0, 30.0, 120.0, 70.0))
        );
        assert_eq!(
            node(&tree, body).bounds(),
            Some(accesskit::Rect::new(20.0, 30.0, 120.0, 70.0)),
            "the body, laid out 0 px tall, covers its panel"
        );
    }

    struct Notes;

    impl crate::Widget for Notes {
        fn accessible_children(&self) -> Vec<AccessibleChild> {
            let lane = AccessibleChild {
                key: 1,
                role: "row",
                label: "Lane C4".into(),
                bounds: AccessibleBounds {
                    x: 0.0,
                    y: 10.0,
                    width: 200.0,
                    height: 10.0,
                },
                ..Default::default()
            };
            let note = AccessibleChild {
                key: 7,
                parent: Some(1),
                role: "gridcell",
                label: "C4, bar 3 beat 2".into(),
                selected: Some(true),
                name: Some("item:2/note:7".into()),
                bounds: AccessibleBounds {
                    x: 40.0,
                    y: 10.0,
                    width: 20.0,
                    height: 10.0,
                },
                ..Default::default()
            };
            let mute = AccessibleChild {
                key: 9,
                parent: Some(1),
                role: "switch",
                label: "Bass mute".into(),
                selected: Some(true),
                bounds: AccessibleBounds {
                    x: 0.0,
                    y: 0.0,
                    width: 10.0,
                    height: 10.0,
                },
                ..Default::default()
            };
            vec![lane, note, mute]
        }
    }

    /// What a custom widget draws is in the tree under it, placed where it
    /// is drawn on the page, and a client's handle on a note finds it again.
    #[test]
    fn a_widget_shows_what_it_draws() {
        let mut canvas = crate::NodeId::default();
        let mut doc = page(|m| {
            let spacer = m.create_element(
                qual_name!("div"),
                vec![attr("style", "display:block;height:100px")],
            );
            canvas = m.create_element(
                qual_name!("div"),
                vec![attr(
                    "style",
                    "display:block;margin-left:50px;width:300px;height:100px",
                )],
            );
            vec![spacer, canvas]
        });
        doc.set_custom_widget(canvas, Box::new(Notes));
        let tree = doc.build_accessibility_tree();

        let note_id = drawn_child_id(canvas, 7);
        let lane_id = drawn_child_id(canvas, 1);
        let find = |id: NodeId| tree.nodes.iter().find(|(n, _)| *n == id).map(|(_, n)| n);
        let note = find(note_id).expect("the note is in the tree");
        let lane = find(lane_id).expect("its lane is in the tree");
        assert_eq!(note.label(), Some("C4, bar 3 beat 2"));
        assert_eq!(note.role(), accesskit::Role::GridCell);
        assert_eq!(note.is_selected(), Some(true));
        assert_eq!(note.author_id(), Some("item:2/note:7"));
        assert_eq!(
            note.bounds(),
            Some(accesskit::Rect::new(90.0, 110.0, 110.0, 120.0))
        );
        assert!(note.supports_action(accesskit::Action::Click));
        let mute = find(drawn_child_id(canvas, 9)).expect("the switch is in the tree");
        assert_eq!(mute.role(), accesskit::Role::Switch);
        assert_eq!(
            mute.toggled(),
            Some(accesskit::Toggled::True),
            "a switch is on, not selected"
        );
        assert_eq!(mute.is_selected(), None);
        assert_eq!(
            lane.children(),
            &[note_id, drawn_child_id(canvas, 9)],
            "the note and the switch sit in its lane"
        );
        assert_eq!(
            node(&tree, canvas).children(),
            &[lane_id],
            "the lane sits in the widget"
        );

        assert_eq!(
            doc.accessibility_target(note_id),
            Some(AccessibilityTarget::Drawn {
                widget: canvas,
                bounds: AccessibleBounds {
                    x: 90.0,
                    y: 110.0,
                    width: 20.0,
                    height: 10.0
                },
            })
        );
        assert_eq!(
            doc.accessibility_target(NodeId(canvas.as_u64())),
            Some(AccessibilityTarget::Element(canvas))
        );
    }

    /// A widget that says it draws these.
    struct Draws(Vec<AccessibleChild>);

    impl crate::Widget for Draws {
        fn accessible_children(&self) -> Vec<AccessibleChild> {
            self.0.clone()
        }
    }

    /// A page with one widget that draws `children`, and the widget.
    fn drawing(children: Vec<AccessibleChild>) -> (BaseDocument, crate::NodeId) {
        let mut canvas = crate::NodeId::default();
        let mut doc = page(|m| {
            canvas = m.create_element(
                qual_name!("div"),
                vec![attr("style", "display:block;width:300px;height:100px")],
            );
            vec![canvas]
        });
        doc.set_custom_widget(canvas, Box::new(Draws(children)));
        (doc, canvas)
    }

    /// The child `key` in `parent`, drawn `x` from the widget's left.
    fn child(key: u64, parent: Option<u64>, label: &str, x: f64) -> AccessibleChild {
        AccessibleChild {
            key,
            parent,
            role: "gridcell",
            label: label.into(),
            bounds: AccessibleBounds {
                x,
                y: 0.0,
                width: 10.0,
                height: 10.0,
            },
            ..Default::default()
        }
    }

    /// What a platform's adapter does with a tree: it panics on a tree
    /// that isn't one. Gives every node a client reaches from the window,
    /// by its label.
    fn read_by_a_client(doc: &BaseDocument) -> Vec<(NodeId, String)> {
        let tree = accesskit_consumer::Tree::new(doc.build_accessibility_tree(), true);
        let mut reached = Vec::new();
        let mut left = vec![tree.state().root()];
        while let Some(node) = left.pop() {
            left.extend(node.children());
            reached.push((node.locate().0, node.label().unwrap_or_default()));
        }
        reached
    }

    /// Two takes stacked on one place, or a note played twice, are one
    /// key to their canvas. Both are in the tree, a client takes it, and
    /// its handle on each finds that one; the same after another build.
    #[test]
    fn children_with_one_key_are_each_in_the_tree() {
        let (doc, canvas) = drawing(vec![
            child(1, None, "Lane", 0.0),
            child(7, Some(1), "First take", 20.0),
            child(7, Some(1), "Second take", 40.0),
            child(7, Some(1), "Third take", 60.0),
        ]);
        let reached = read_by_a_client(&doc);
        assert_eq!(
            reached,
            read_by_a_client(&doc),
            "the same ids from the next build"
        );
        for (label, x) in [
            ("First take", 20.0),
            ("Second take", 40.0),
            ("Third take", 60.0),
        ] {
            let found: Vec<_> = reached.iter().filter(|(_, l)| l == label).collect();
            assert_eq!(found.len(), 1, "{label} is in the tree once");
            let Some(AccessibilityTarget::Drawn { widget, bounds }) =
                doc.accessibility_target(found[0].0)
            else {
                panic!("{label} is found again by its id");
            };
            assert_eq!((widget, bounds.x), (canvas, x), "{label}");
        }
        assert!(
            reached
                .iter()
                .any(|(id, l)| *id == drawn_child_id(canvas, 7) && l == "First take"),
            "the first keeps the id it has alone"
        );
    }

    /// The key made for a repeated child is never one the widget uses.
    #[test]
    fn a_key_made_for_a_repeated_child_is_not_another_childs() {
        let (made, _) = drawing(vec![child(7, None, "a", 0.0), child(7, None, "b", 0.0)]);
        let widget = *made.custom_widget_nodes.iter().next().expect("the widget");
        let second = made.accessible_children_of(widget).expect("its children")[1].key;
        let (doc, _) = drawing(vec![
            child(7, None, "a", 0.0),
            child(7, None, "b", 0.0),
            child(second, None, "c", 0.0),
        ]);
        let drawn = read_by_a_client(&doc);
        for label in ["a", "b", "c"] {
            assert_eq!(drawn.iter().filter(|(_, l)| l == label).count(), 1);
        }
    }

    /// Children that name each other, or themselves, as their parent are
    /// still reached from the window: a loop hangs from nothing, and a
    /// client asking for a node's ancestors would never come to an end.
    #[test]
    fn children_that_are_each_others_parents_sit_in_the_widget() {
        let (doc, _) = drawing(vec![
            child(5, Some(3), "on the loop", 0.0),
            child(2, Some(3), "two", 0.0),
            child(3, Some(2), "three", 0.0),
            child(4, Some(4), "itself", 0.0),
            child(4, Some(4), "itself again", 0.0),
        ]);
        let reached = read_by_a_client(&doc);
        for label in ["on the loop", "two", "three", "itself", "itself again"] {
            assert!(
                reached.iter().any(|(_, l)| l == label),
                "{label} is reached from the window"
            );
        }
    }

    /// A focused field whose panel is then hidden is not in the tree; the
    /// tree's focus must be, or the adapter panics.
    #[test]
    fn a_hidden_elements_focus_is_the_windows() {
        let (mut panel, mut field) = Default::default();
        let mut doc = page(|m| {
            panel = m.create_element(qual_name!("div"), vec![attr("style", "display:block")]);
            field = m.create_element(
                qual_name!("div"),
                vec![attr("style", "display:block;width:10px;height:10px")],
            );
            m.append_children(panel, &[field]);
            vec![panel]
        });
        assert!(doc.set_focus_to(field));
        assert_eq!(
            doc.build_accessibility_tree().focus,
            NodeId(field.as_u64()),
            "a shown element's focus is its own"
        );
        doc.mutate()
            .set_attribute(panel, qual_name!("style"), "display:none");
        doc.resolve(0.0);
        read_by_a_client(&doc);
    }

    /// An element made under a `display: none` parent after the last
    /// restyle has style data but no primary style (stylo does not style
    /// below `display: none`). Building the tree asked it whether it was
    /// hidden and unwrapped that style: any accessibility client (a screen
    /// reader, an automation tool focusing the window) panicked the app in
    /// stylo's `ElementStyles::primary`.
    #[test]
    fn a_tree_passes_elements_that_were_never_styled() {
        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(400, 300, 1.0, ColorScheme::Light)),
            ..Default::default()
        });
        let root_id = doc.root_node().id;
        let style = |value: &str| Attribute {
            name: qual_name!("style"),
            value: value.to_string(),
        };
        let mut mutator = doc.mutate();
        let html = mutator.create_element(qual_name!("html"), vec![style("display:block")]);
        let body = mutator.create_element(qual_name!("body"), vec![style("display:block")]);
        let shown = mutator.create_element(qual_name!("div"), vec![style("display:block")]);
        let hidden = mutator.create_element(qual_name!("div"), vec![style("display:none")]);
        mutator.append_children(body, &[shown, hidden]);
        mutator.append_children(html, &[body]);
        mutator.append_children(root_id, &[html]);
        drop(mutator);
        doc.resolve(0.0);

        let mut mutator = doc.mutate();
        let late = mutator.create_element(qual_name!("div"), vec![]);
        mutator.append_children(hidden, &[late]);
        drop(mutator);
        doc.resolve(0.0);
        let unstyled = doc.nodes[late]
            .try_stylo_element_data()
            .is_some_and(|d| d.has_data() && d.primary_styles().is_none());
        assert!(
            unstyled,
            "the setup needs an element with data and no style"
        );

        let tree = doc.build_accessibility_tree();
        let has = |id: crate::NodeId| tree.nodes.iter().any(|(n, _)| *n == NodeId(id.as_u64()));
        assert!(has(shown), "a shown element is in the tree");
        assert!(
            !has(hidden) && !has(late),
            "what is under display: none is not"
        );
    }
}
