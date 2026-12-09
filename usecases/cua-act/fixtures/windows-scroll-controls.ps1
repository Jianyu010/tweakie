# A small WinForms window with one scrollable list and one button, so the scroll live case can
# prove a container scrolls through its accessibility pattern and a node without one is refused.
# Synthetic: no user data, no file system access. The runner copies this script into a temporary
# directory and starts it with `-File`.

Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing

$form = New-Object System.Windows.Forms.Form
$form.Text = [System.IO.Path]::GetFileName($PSCommandPath)
$form.StartPosition = 'CenterScreen'
$form.ClientSize = New-Object System.Drawing.Size(520, 300)

$list = New-Object System.Windows.Forms.ListBox
$list.Name = 'FixtureList'
$list.AccessibleName = 'Fixture list'
$list.Location = New-Object System.Drawing.Point(20, 20)
$list.Size = New-Object System.Drawing.Size(260, 160)
for ($i = 1; $i -le 80; $i++) {
    [void]$list.Items.Add("Fixture item $i")
}

$apply = New-Object System.Windows.Forms.Button
$apply.Name = 'FixtureApply'
$apply.Text = 'Fixture apply'
$apply.AccessibleName = 'Fixture apply'
$apply.Location = New-Object System.Drawing.Point(320, 20)
$apply.Size = New-Object System.Drawing.Size(140, 30)

$form.Controls.AddRange(@($list, $apply))
[void]$form.ShowDialog()
