//! Help screen text.

pub const TEXT: &str = r#"C-v is the prefix for all mmux commands
    h/C-h        display help
    C-d          detach this client
    <arrows>     select pane
    S-PgUp/S-PgDn  scroll the pane's history
    drag         select text in a pane; releasing copies it
    C-v p        paste the last copied selection
    C-{0,1,2,3}  {close,toggle monocle,open below,open right} current pane
    m/C-m        open memory panel
    t/C-t        open project switcher
    C-v          send C-v to pane

open pane
    Up/Down      select integration
    PgUp/PgDn    page
    Enter        open

projects
    Up/Down      select
    PgUp/PgDn    page
    Enter        switch
    C-r          rename
    C-s          filter (type to filter)
    C-n          new project
    C-d          archive / delete archived
    C-b          archived list
    C-g          cancel filter / close

project path
    type         filter list / enter a path
    Up/Down      select directory
    PgUp/PgDn    page
    Enter        choose path / create filtered name
    Right        enter directory
    Left         parent directory
    Backspace    edit filter / parent when empty
    C-u          clear filter
    C-h          toggle hidden directories
    C-n          create directory (prefilled from filter)
    C-d          delete empty directory
    C-g          cancel filter / close

memories
    Up/Down      select
    PgUp/PgDn    page list
    C-u/C-f      scroll preview
    Enter        edit / restore archived
    C-r          rename
    C-s          filter (type to filter)
    C-n          new memory
    C-d          archive / delete archived
    C-b          archived list
    C-g          cancel filter / close

C-g to cancel mmux actions"#;
