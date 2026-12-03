# Record with: CLAUDE_CONFIG_DIR=~/.claude demo/swarm-setup.sh /tmp/perchdemo && vhs demo/swarm.tape
# Uses a real Claude Code; the folder must be trusted once beforehand.
Output assets/swarm.mp4

Set Shell bash
Set FontSize 13
Set Width 1400
Set Height 820
Set Padding 14
Set TypingSpeed 18ms
Set PlaybackSpeed 1.4
Set Framerate 15
Set Theme "Catppuccin Mocha"
Set WindowBar Colorful

Hide
Type "unset $(env | grep -o '^CLAUDE[A-Z_]*'); export HOME=/tmp/perchdemo SHELL=/bin/bash && source ~/.bashrc && cd ~/projects/shop && clear"
Enter
Sleep 500ms
Show

Type "perch --show-keys"
Sleep 400ms
Enter
Sleep 6s

Type "Review src/ for bugs: spawn one perch agent per file (cart, auth, search). Read-only, each replies with a short bug list. Then wait for them and give me one combined list."
Sleep 500ms
Enter
Sleep 36s

# read the merged result full size
Ctrl+B
Sleep 600ms
Type "z"
Sleep 5s
Ctrl+B
Sleep 600ms
Type "z"
Sleep 2.5s
