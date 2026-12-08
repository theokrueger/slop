/**
 * A filterable list for the `/subagent` dialogs.
 *
 * `ctx.ui.select()` shows a fixed list with no search, and the model catalogue
 * runs to hundreds of rows. This pairs an `Input` with the same `SelectList`,
 * fuzzy filter, and theme pi's own pickers use, so typing narrows the list and
 * the keys behave as they do elsewhere. Non-TUI sessions keep the plain dialog:
 * `ctx.ui.custom()` is TUI-only.
 */

import type {
  Keybinding,
  KeybindingsManager,
  SelectItem,
  SelectListTheme,
} from "@earendil-works/pi-tui";
import {
  Container,
  type Focusable,
  fuzzyFilter,
  Input,
  SelectList,
  Spacer,
  Text,
} from "@earendil-works/pi-tui";
import {
  DynamicBorder,
  getSelectListTheme,
  type Theme,
} from "@earendil-works/pi-coding-agent";

/** Rows shown at once; anything longer scrolls. */
const VISIBLE = 10;
/** Keys the list owns; everything else is typed into the search box. */
const NAV: Keybinding[] = [
  "tui.select.up",
  "tui.select.down",
  "tui.select.pageUp",
  "tui.select.pageDown",
  "tui.select.confirm",
  "tui.select.cancel",
];

export class FilterList extends Container implements Focusable {
  private readonly items: SelectItem[];
  private readonly done: (value: string | undefined) => void;
  private readonly keybindings: KeybindingsManager;
  private readonly query = new Input({ placeholder: "filter" });
  private list: SelectList;
  /** Index of the list among the children, where a filtered rebuild goes. */
  private readonly slot: number;

  constructor(
    title: string,
    items: SelectItem[],
    theme: Theme,
    keybindings: KeybindingsManager,
    done: (value: string | undefined) => void,
  ) {
    super();
    this.items = items;
    this.done = done;
    this.keybindings = keybindings;

    // An explicit color: jiti's module cache leaves DynamicBorder's default
    // global theme undefined for extensions.
    const border = new DynamicBorder((text) => theme.fg("accent", text));
    this.addChild(border);
    this.addChild(new Text(theme.fg("accent", theme.bold(title)), 0, 0));
    this.addChild(new Spacer(1));
    this.addChild(this.query);
    this.addChild(new Spacer(1));

    this.slot = this.children.length;
    this.list = this.build(items);
    this.addChild(this.list);

    const confirm = keybindings.getKeys("tui.select.confirm").join("/");
    const cancel = keybindings.getKeys("tui.select.cancel").join("/");
    this.addChild(new Spacer(1));
    this.addChild(
      new Text(
        theme.fg("dim", `  Type to filter · ${confirm} select · ${cancel} cancel`),
        0,
        0,
      ),
    );
    this.addChild(border);

    this.query.onSubmit = () => this.list.handleInput("\r");
  }

  get focused(): boolean {
    return this.query.focused;
  }

  set focused(value: boolean) {
    this.query.focused = value;
  }

  handleInput(data: string): void {
    if (NAV.some((id) => this.keybindings.matches(data, id))) {
      this.list.handleInput(data);
      return;
    }

    // Cursor keys leave the query alone; only a changed query refilters.
    const before = this.query.getValue();
    this.query.handleInput(data);
    const query = this.query.getValue();
    if (query === before) return;

    const items = query
      ? fuzzyFilter(
          this.items,
          query,
          // The label and description are what the user can see, so they must
          // be searchable too: "session" finds the inherit row.
          (item) => `${item.label} ${item.value} ${item.description ?? ""}`,
        )
      : this.items;
    this.list = this.build(items);
    this.children[this.slot] = this.list;
  }

  private build(items: SelectItem[]): SelectList {
    const theme: SelectListTheme = getSelectListTheme();
    const list = new SelectList(items, Math.min(Math.max(items.length, 1), VISIBLE), theme);
    list.onSelect = (item) => this.done(item.value);
    list.onCancel = () => this.done(undefined);
    return list;
  }
}
