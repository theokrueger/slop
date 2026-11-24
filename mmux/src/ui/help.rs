//! Help screen text.

pub const TEXT: &str = r#"C-v is the prefix for all mmux commands
    h/C-h        display help
    C-d          detach this client
    <arrows>     select pane
    C-{0,2,3}    {close,open below,open right} current pane
    m/C-m        open memory panel
    t/C-t        open project switcher
    C-v          send C-v to pane

open pane
    Up/Down      select integration
    Enter        open
    C-g          cancel

projects
    Up/Down      select
    Enter        switch
    C-r          rename
    C-s          filter
    C-n          new project
    C-k          archive / delete archived
    C-b          archived list
    C-g          close

memories
    Up/Down      select
    Enter        edit / restore archived
    C-r          rename
    C-s          filter
    C-n          new memory
    C-k          archive / delete archived
    C-b          archived list
    C-g          close

C-g to cancel mmux actions"#;
