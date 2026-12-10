# A small WPF window with one button that opens a context menu in its own popup window, so the
# open-menu live case can prove the menu is read as its own window and its item becomes
# addressable. Synthetic: no user data, no file system access. The runner copies this script into
# a temporary directory and starts it with `-File`.

Add-Type -AssemblyName PresentationFramework

$window = New-Object System.Windows.Window
$window.Title = [System.IO.Path]::GetFileName($PSCommandPath)
$window.Width = 360
$window.Height = 180
$window.WindowStartupLocation = 'CenterScreen'

$menu = New-Object System.Windows.Controls.ContextMenu
$item = New-Object System.Windows.Controls.MenuItem
$item.Name = 'FixtureMenuOne'
$item.Header = 'Fixture item one'
[void]$menu.Items.Add($item)

$open = New-Object System.Windows.Controls.Button
$open.Name = 'FixtureOpen'
$open.Content = 'Fixture open'
$open.Width = 140
$open.Height = 30
$open.HorizontalAlignment = 'Left'
$open.VerticalAlignment = 'Top'
$open.Margin = '20,20,0,0'
$open.ContextMenu = $menu
$open.Add_Click({
    $menu.PlacementTarget = $open
    $menu.IsOpen = $true
})

$window.Content = $open
[void]$window.ShowDialog()
