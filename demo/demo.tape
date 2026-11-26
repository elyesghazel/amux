# Record with: demo/setup.sh /tmp/amuxdemo && vhs demo/demo.tape
Output assets/demo.gif

Set Shell bash
Set FontSize 15
Set Width 1300
Set Height 720
Set Padding 16
Set TypingSpeed 45ms
Set Theme "Catppuccin Mocha"
Set WindowBar Colorful

Hide
Type "export HOME=/tmp/amuxdemo SHELL=/bin/bash && source ~/.bashrc && cd ~/projects/api && clear"
Enter
Sleep 500ms
Show

Type "amux claude"
Sleep 400ms
Enter
Sleep 1s
Type "add rate limiting to /login"
Sleep 300ms
Enter
Sleep 1.5s

# second workspace, second agent
Ctrl+B
Type "c"
Sleep 600ms
Type "cd ~/projects/web && claude"
Enter
Sleep 1s
Type "make the navbar responsive"
Sleep 300ms
Enter
Sleep 1.2s

# go do something else in a third workspace
Ctrl+B
Type "c"
Sleep 600ms
Type "cd ~ && ls projects"
Enter
Sleep 6.5s

# both agents rang: jump to the one that needs you
Alt+u
Sleep 2.5s
Type "y"
Sleep 5s

# the ring inbox
Ctrl+B
Type "i"
Sleep 2.5s
Escape
Sleep 500ms
Ctrl+B
Type "1"
Sleep 2.5s
