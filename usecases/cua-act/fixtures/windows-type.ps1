# A small WPF window with one text field, so the live-type case can prove a `type` focuses it,
# goes through its own confirmation and verifies the changed value. Synthetic: no user data, no
# file system access. The runner copies this script into a temporary directory and starts it
# with `-File`.

Add-Type -AssemblyName PresentationFramework

$window = New-Object System.Windows.Window
$window.Title = [System.IO.Path]::GetFileName($PSCommandPath)
$window.Width = 420
$window.Height = 160
$window.WindowStartupLocation = 'CenterScreen'

$field = New-Object System.Windows.Controls.TextBox
$field.Name = 'FixtureTypeField'
$field.Text = 'fixture'
$field.Width = 340
$field.Margin = '20,20,0,0'
$field.VerticalAlignment = 'Top'
[System.Windows.Automation.AutomationProperties]::SetName($field, 'Fixture type field')

$window.Content = $field
[void]$window.ShowDialog()
