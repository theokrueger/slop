//! Help screen text.

pub const TEXT: &str = r#"C-v is the prefix for all mmux commands
    h/C-h        display help
    C-d          detach this client
    <arrows>     select pane
    C-{0,2,3}    {close,split down,split right} current pane
    m/C-m        open memory panel
    t/C-t        open project switcher
    C-v          send C-v to pane

projects
    Up/Down      select
    Enter        switch
    C-s          filter
    C-n          new project
    C-k          archive / delete archived
    C-b          archived list
    C-g          close

memories
    Up/Down      select
    Enter        view / restore archived
    C-s          filter
    C-n          new memory
    C-k          archive / delete archived
    C-b          archived list
    C-g          close

C-g to cancel mmux actions"#;
