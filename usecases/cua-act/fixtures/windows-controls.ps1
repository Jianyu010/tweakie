# A small WinForms window whose controls have fixed names, so the cua-act live cases can
# resolve the same identities on every run. Synthetic: no user data, no file system access.
# The runner copies this script into a temporary directory and starts it with `-File`.

Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing

$form = New-Object System.Windows.Forms.Form
$form.Text = [System.IO.Path]::GetFileName($PSCommandPath)
$form.StartPosition = 'CenterScreen'
$form.ClientSize = New-Object System.Drawing.Size(520, 420)

$toggle = New-Object System.Windows.Forms.CheckBox
$toggle.Name = 'FixtureToggle'
$toggle.Text = 'Fixture toggle'
$toggle.AccessibleName = 'Fixture toggle'
$toggle.Location = New-Object System.Drawing.Point(20, 20)
$toggle.AutoSize = $true

$radio = New-Object System.Windows.Forms.RadioButton
$radio.Name = 'FixtureRadio'
$radio.Text = 'Fixture radio'
$radio.AccessibleName = 'Fixture radio'
$radio.Location = New-Object System.Drawing.Point(20, 50)
$radio.AutoSize = $true

$tabs = New-Object System.Windows.Forms.TabControl
$tabs.Location = New-Object System.Drawing.Point(20, 80)
$tabs.Size = New-Object System.Drawing.Size(460, 120)
$pageOne = New-Object System.Windows.Forms.TabPage
$pageOne.Name = 'FixtureTabOne'
$pageOne.Text = 'Fixture tab one'
$pageTwo = New-Object System.Windows.Forms.TabPage
$pageTwo.Name = 'FixtureTabTwo'
$pageTwo.Text = 'Fixture tab two'
$tabs.TabPages.AddRange(@($pageOne, $pageTwo))
$tabs.SelectedIndex = 0

$tree = New-Object System.Windows.Forms.TreeView
$tree.Name = 'FixtureTree'
$tree.Location = New-Object System.Drawing.Point(20, 210)
$tree.Size = New-Object System.Drawing.Size(220, 140)
$root = $tree.Nodes.Add('Fixture parent')
[void]$root.Nodes.Add('Fixture child')
$tree.ExpandAll()
$tree.SelectedNode = $root

$field = New-Object System.Windows.Forms.TextBox
$field.Name = 'FixtureField'
$field.AccessibleName = 'Fixture field'
$field.Text = 'fixture'
$field.Location = New-Object System.Drawing.Point(260, 210)
$field.Size = New-Object System.Drawing.Size(220, 24)

$apply = New-Object System.Windows.Forms.Button
$apply.Name = 'FixtureApply'
$apply.Text = 'Fixture apply'
$apply.AccessibleName = 'Fixture apply'
$apply.Location = New-Object System.Drawing.Point(260, 250)
$apply.Size = New-Object System.Drawing.Size(120, 30)

$form.Controls.AddRange(@($toggle, $radio, $tabs, $tree, $field, $apply))
[void]$form.ShowDialog()
