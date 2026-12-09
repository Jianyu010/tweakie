# A small WinForms window with one scrollable details list and one button, so the scroll-to live
# case can prove a named offscreen row is brought into view through its own scroll-item pattern
# and becomes addressable in the renewed snapshot, and a node without scrolling is refused. One
# row is named "Fixture target" with surrounding spaces, matching what the snapshot renders after
# trimming, and starts below the visible page. Synthetic: no user data, no file system access.
# The runner copies this script into a temporary directory and starts it with `-File`.

Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing

$form = New-Object System.Windows.Forms.Form
$form.Text = [System.IO.Path]::GetFileName($PSCommandPath)
$form.StartPosition = 'CenterScreen'
$form.ClientSize = New-Object System.Drawing.Size(520, 300)

$list = New-Object System.Windows.Forms.ListView
$list.Name = 'FixtureList'
$list.AccessibleName = 'Fixture list'
$list.Location = New-Object System.Drawing.Point(20, 20)
$list.Size = New-Object System.Drawing.Size(260, 160)
$list.View = 'Details'
$list.HeaderStyle = 'None'
[void]$list.Columns.Add('Item', 220)
for ($i = 1; $i -le 80; $i++) {
    $label = if ($i -eq 15) { '  Fixture target  ' } else { "Fixture item $i" }
    [void]$list.Items.Add($label)
}

$apply = New-Object System.Windows.Forms.Button
$apply.Name = 'FixtureApply'
$apply.Text = 'Fixture apply'
$apply.AccessibleName = 'Fixture apply'
$apply.Location = New-Object System.Drawing.Point(320, 20)
$apply.Size = New-Object System.Drawing.Size(140, 30)

$form.Controls.AddRange(@($list, $apply))
[void]$form.ShowDialog()
