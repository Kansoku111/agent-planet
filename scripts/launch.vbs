' Starts Agent Desk Pi for the Start menu / taskbar shortcut, without a console window.
' In an install the program is beside this folder; in a source checkout it is the release
' build.
Option Explicit
Dim shell, fso, root, program, code
Set shell = CreateObject("WScript.Shell")
Set fso = CreateObject("Scripting.FileSystemObject")
root = fso.GetParentFolderName(fso.GetParentFolderName(WScript.ScriptFullName))
program = root & "\agent-desk-pi.exe"
If Not fso.FileExists(program) Then program = root & "\target\release\ad-server.exe"
If Not fso.FileExists(program) Then
  MsgBox "Agent Desk Pi was not found in " & root, vbExclamation, "Agent Desk Pi"
  WScript.Quit 1
End If
shell.CurrentDirectory = root
code = shell.Run("""" & program & """ launch", 0, True)
If code <> 0 Then
  MsgBox "Agent Desk Pi could not start." & vbCrLf & vbCrLf & _
    "Details: %APPDATA%\AgentDeskPi\launcher.log", vbExclamation, "Agent Desk Pi"
  WScript.Quit code
End If
