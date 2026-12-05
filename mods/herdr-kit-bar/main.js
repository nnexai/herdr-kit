import { View, div, svg } from 'gpui-kit';
import { h_flex, v_flex, Button, HoverCard } from 'gpui-base';
import { theme, props, shared, run, exec } from 'herdr';

// Producers own collection, lifecycle and formatting. This view only composes
// their published readouts with host chrome and forwards explicit clicks.
const coordKey = 'herdr-kit.coord.readout.v1';
const usageKey = 'herdr-kit.usage.readout.v1';
let maintaining = false;
function read(key, mod) {
  const value = mod ? shared(key) : null;
  return value?.schema_version === 1 && value.mod === mod ? value : null;
}

const fillPercent = used => used <= 0 ? 0 : Math.min(100, Math.max(1.5, Math.round(used * 10000) / 100));

function usageHoverCard(vm, t) {
  const hover = vm?.hover;
  const fg = t.foreground;
  const card = v_flex().w(260).p(10).gap(6).rounded(7).border(1).border_color(t.input).bg(t.popover).shadow_lg();
  const stamp = hover?.updated ? (hover.stale ? `Stale · ${hover.updated}` : hover.updated) : (hover?.collecting ? 'Checking…' : '');
  const header = h_flex().gap(8).items_center().justify_between()
    .child(div().text_size(12).font_semibold().text_color(fg).child('Subscription limits'));
  if (stamp) {
    header.child(div().font_family('JetBrains Mono').flex_shrink_0().text_size(11).text_color(hover?.stale ? t.working : t.muted).child(stamp));
  }
  card.child(header);
  if (hover?.state === 'ready' && hover.provider && hover.window) {
    const roleColor = hover.role === 'blocked' ? t.blocked : hover.role === 'working' ? t.working : hover.used === 0 ? t.muted : fg;
    const peak = v_flex().gap(4)
      .child(h_flex().gap(6).items_baseline().min_w(0)
        .child(div().flex_shrink_0().text_size(12).font_medium().text_color(fg).child(hover.provider))
        .child(div().flex_1().min_w(0).truncate().text_size(11.5).text_color(t.muted).child(hover.window))
        .child(div().font_family('JetBrains Mono').flex_shrink_0().text_size(12).font_semibold().text_color(roleColor).child(hover.amount)));
    if (hover.used !== null && !hover.unlimited) {
      const visualPct = fillPercent(hover.used);
      const barColor = hover.used > 0.95 ? t.blocked : hover.used > 0.8 ? t.working : t.accent;
      const groove = div().w_full().h(4).rounded(2).bg(t.selected).overflow_hidden();
      if (visualPct > 0) groove.child(div().w(`${visualPct}%`).h_full().rounded(2).bg(barColor));
      peak.child(groove);
    }
    if (hover.credits) {
      peak.child(div().text_size(11).text_color(t.muted).child(hover.credits));
    }
    card.child(peak);
  } else {
    const status = hover?.status
      || (vm?.state === 'unavailable' ? 'Usage unavailable' : vm?.state === 'ready' ? 'No providers signed in' : 'Reading local usage…');
    card.child(div().text_size(11.5).text_color(t.muted).child(status));
  }
  card.child(div().pt(6).border_t(1).border_color(t.border).text_size(11).text_color(t.muted).child(hover?.hint || 'Click for details'));
  return card;
}

export default class KitBar extends View {
  init(_p, cx) {
    this.options = props() ?? {};
    this.width = 1000;
    this.coordFocus = cx.focus_handle();
    this.usageFocus = cx.focus_handle();
    cx.timer.every(3000, cx => cx.notify());
    if (this.options.manager) {
      this.maintain(cx);
      cx.timer.every(21600000, cx => this.maintain(cx));
    }
  }
  maintain(cx) {
    if (maintaining) return;
    maintaining = true;
    cx.spawn(async () => {
      try {
        await exec(this.options.manager, ['--data-dir', this.options.data_dir, 'update', 'maintain'], {timeout:600000});
      } catch (_) {} finally { maintaining = false; }
    });
  }
  // Folded to the sidebar rail, the item keeps only its icon; the icon still
  // takes the attention colour when a delegate needs the person.
  coord(t, iconOnly = false) {
    const vm = read(coordKey, this.options.coord_mod);
    const content = h_flex().min_w(0).gap(6).items_center().overflow_hidden();
    if (vm) {
      const icon = svg(vm.icon_path).size(13);
      if (vm.state === 'starting') icon.spin(900);
      content.child(div().text_color(t[vm.iconRole] || t.dim).child(icon));
      if (!iconOnly && vm.tier === 'full') content.child(div().min_w(0).truncate().child(vm.text));
      else if (!iconOnly && vm.tier === 'dots') {
        if (vm.state === 'running' && vm.segments?.length) {
          for (const s of vm.segments) content.child(h_flex().gap(3).items_center()
            .child(div().size(6).rounded(3).bg(t[s.role === 'blocked' ? 'blocked' : s.key === 'running' ? 'working' : 'dim']))
            .child(div().text_color(t.muted).child(s.compact)));
          if (vm.stale) content.child(div().text_color(t.dim).child('~'));
        } else content.child(div().min_w(0).truncate().child(vm.compactText));
      }
    } else if (!iconOnly) content.child('…');
    const label = vm?.state === 'running' && this.options.coord_ui_mod
      ? vm.tooltip.replace('Click to focus the coordinator.', 'Click to open the Coordinator dialog.')
      : vm?.tooltip ?? 'Reading coordinator status';
    return Button.new('coord-readout').track_focus(this.coordFocus).tab_index(0)
      .w(iconOnly ? 28 : 80).flex_shrink_0().h(26).px(iconOnly ? 0 : 6).min_w(0).rounded(7).border(1)
      .when(iconOnly, el => el.justify_center()).when(!iconOnly, el => el.justify_start())
      .border_color(this.coordFocus.is_focused() ? t.accent : t.chrome)
      .hover(s => s.bg(t.hover).text_color(t.foreground)).tooltip(label).accessibility_label(label)
      .on_click(() => {
        if (vm?.click === 'none') return;
        if (vm?.state === 'running') {
          if (this.options.coord_ui_mod) run(`${this.options.coord_ui_mod}.show`, {});
          else {
            const terminal = shared('herdr-kit.coord.status.v1')?.coordinator?.terminal;
            if (terminal) run('agent.focus', {terminal});
          }
        } else {
          const command = vm?.click === 'up' ? 'start-coordinator' : 'reread-status';
          run(`${this.options.coord_mod}.${command}`, {});
        }
      })
      .on_mouse_down('right', (_e,cx) => {
        cx.stop_propagation();
        if (this.options.coord_ui_mod) run(`${this.options.coord_ui_mod}.show`, {});
      })
      .child(content);
  }
  usage(t) {
    const vm = read(usageKey, this.options.usage_mod);
    const label = vm?.label ?? 'Reading subscription limits. Open details';
    const content = h_flex().min_w(0).gap(5).items_center().overflow_hidden().child(div().flex_shrink_0().child('Limits'));
    if (!vm || vm.state === 'loading') content.child('…');
    else if (vm.state === 'unavailable') content.child('unavailable');
    else if (vm.provider) {
      // The provider gives way first: it truncates so the amount stays whole.
      content.child(div().min_w(0).truncate().text_color(t.muted).child(vm.provider));
      content.child(div().flex_shrink_0().text_color(t[vm.role] || t.dim).child(vm.amount));
      if (vm.additional) content.child(div().flex_shrink_0().child(`+${vm.additional}`));
    }
    const button = Button.new('usage-readout').track_focus(this.usageFocus).tab_index(0)
      .min_w(0).h(26).px(6).items_center().justify_end().overflow_hidden()
      .bg(t.chrome).rounded(7).border(1)
      .border_color(this.usageFocus.is_focused() ? t.accent : t.chrome)
      .hover(s => s.bg(t.hover).text_color(t.foreground)).text_color(t.dim)
      .accessibility_label(label)
      .on_click(() => run(`${this.options.usage_mod}.show`, {})).child(content);
    return HoverCard.new('usage-hover').anchor('bottom_right').open_delay(350).close_delay(120)
      .trigger(button).content(usageHoverCard(vm, t));
  }
  // The kit row under the sidebar footer: coordinator on the left, limits on the
  // right. Machine, branch and agent counts live in Herdr's own sidebar and pane
  // headers, so this row does not repeat them.
  render() {
    const t = theme(), rail = this.width < 120;
    const root = h_flex().size_full().gap(8).items_center().bg(t.chrome).text_size(11.8).text_color(t.muted)
      .on_size_change((size,cx) => { if (this.width !== size.width) { this.width = size.width; cx.notify(); } });
    if (rail) return root.justify_center().when(Boolean(this.options.coord_mod), el => el.child(this.coord(t, true)));
    return root.px(9).justify_between()
      .when(Boolean(this.options.coord_mod), el => el.child(this.coord(t)))
      .when(Boolean(this.options.usage_mod), el => el.child(this.usage(t)));
  }
}
