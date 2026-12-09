Virtual Display Driver (MttVDD), release 25.7.23, driver-only package
https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/download/25.7.23/VirtualDisplayDriver-x86.Driver.Only.zip
(the project's "x86" label is its amd64 build; the .inf is NTamd64, DriverVer 11.30.4.434)
zip sha256 e24210692b442b39af763536330ce78b423f19342b7a7792c26de3944e418b3a. MIT licence, see LICENSE.
Signed package: MttVDD.inf, MttVDD.dll, mttvdd.cat must stay byte-identical. vdd_settings.xml is not shipped:
sill-windows writes its own under %ProgramFiles%\SillWindows\vdd and points the driver at it (HKLM\SOFTWARE\MikeTheTech\VirtualDisplayDriver VDDPATH).
