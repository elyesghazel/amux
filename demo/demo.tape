# Record with: demo/setup.sh /tmp/perchdemo && vhs demo/demo.tape
Output assets/demo.gif

Set Shell bash
Set FontSize 15
Set Width 1300
Set Height 760
Set Padding 16
Set TypingSpeed 45ms
Set Theme "Catppuccin Mocha"
Set WindowBar Colorful

Hide
Type "export HOME=/tmp/perchdemo SHELL=/bin/bash && source ~/.bashrc && cd ~/projects/api && clear"
Enter
Sleep 500ms
Show

# start perch with an agent in the first workspace
Type "perch --show-keys claude"
Sleep 400ms
Enter
Sleep 1s
Type "add rate limiting to /login"
Sleep 300ms
Enter
Sleep 1.2s

# split: a shell next to the agent, another below it
Ctrl+B
Sleep 700ms
Type "|"
Sleep 900ms
Type "git log --oneline"
Enter
Sleep 900ms
Ctrl+B
Sleep 700ms
Type "-"
Sleep 900ms
Type "ls src"
Enter
Sleep 900ms

# second workspace with a second agent
Ctrl+B
Sleep 700ms
Type "c"
Sleep 900ms
Type "cd ~/projects/web && claude"
Enter
Sleep 900ms
Type "make the navbar responsive"
Sleep 300ms
Enter
Sleep 1.2s

# back to the first workspace and wait
Ctrl+B
Sleep 700ms
Type "1"
Sleep 6s

# jump straight to the agent that needs you
Alt+u
Sleep 2.2s
Type "y"
Sleep 4.5s

# the ring inbox, jump to the finished one
Ctrl+B
Sleep 700ms
Type "i"
Sleep 1.8s
Down
Sleep 700ms
Enter
Sleep 1.5s

# zoom the agent pane in and out
Ctrl+B
Sleep 700ms
Type "z"
Sleep 1.8s
Ctrl+B
Sleep 700ms
Type "z"
Sleep 2s
