; *** UU Lite v3 — Inno Setup 6.7 简体中文完整语言包 ***

[LangOptions]
LanguageName=简体中文
LanguageID=$0804
LanguageCodePage=936
DialogFontName=Microsoft YaHei UI
DialogFontSize=9
WelcomeFontName=Microsoft YaHei UI
WelcomeFontSize=15

[Messages]

; *** 标题
SetupAppTitle=安装 - UU Lite 远程
SetupWindowTitle=安装 - %1
UninstallAppTitle=卸载
UninstallAppFullTitle=卸载 %1

; *** 通用弹窗标题
InformationTitle=提示
ConfirmTitle=确认
ErrorTitle=错误

; *** 加载器
SetupLdrStartupMessage=即将安装 %1，是否继续？
LdrCannotCreateTemp=无法创建临时文件，安装已中止
LdrCannotExecTemp=无法在临时目录中执行文件，安装已中止
HelpTextNote=

; *** 启动错误
LastErrorMessage=%1。%n%n错误代码 %2：%3
SetupFileMissing=安装目录中缺少文件 %1，请重新获取完整安装包。
SetupFileCorrupt=安装文件已损坏，请重新下载安装包。
SetupFileCorruptOrWrongVer=安装文件已损坏或与当前安装程序版本不兼容。
InvalidParameter=命令行参数无效：%n%n%1
SetupAlreadyRunning=安装程序已在运行中。
WindowsVersionNotSupported=本软件不支持当前 Windows 版本。
WindowsServicePackRequired=本软件需要 %1 Service Pack %2 或更高版本。
NotOnThisPlatform=本软件无法在 %1 上运行。
OnlyOnThisPlatform=本软件仅支持在 %1 上运行。
OnlyOnTheseArchitectures=本软件仅支持以下处理器架构的 Windows 系统：%n%n%1
WinVersionTooLowError=本软件需要 %1 %2 或更高版本。
WinVersionTooHighError=本软件无法安装在 %1 %2 或更高版本上。
AdminPrivilegesRequired=安装本软件需要管理员权限，请以管理员身份运行。
PowerUserPrivilegesRequired=安装本软件需要管理员或 Power Users 权限。
SetupAppRunningError=检测到 %1 正在运行。%n%n请先关闭所有正在运行的实例，然后点击「确定」继续，或点击「取消」退出。
UninstallAppRunningError=检测到 %1 正在运行。%n%n请先关闭所有正在运行的实例，然后点击「确定」继续，或点击「取消」退出。

; *** 权限模式
PrivilegesRequiredOverrideTitle=选择安装模式
PrivilegesRequiredOverrideInstruction=请选择安装模式
PrivilegesRequiredOverrideText1=可以为所有用户安装 %1（需要管理员权限），或仅为您当前账户安装。
PrivilegesRequiredOverrideText2=可以仅为您当前账户安装 %1，或为所有用户安装（需要管理员权限）。
PrivilegesRequiredOverrideAllUsers=为所有用户安装(&A)
PrivilegesRequiredOverrideAllUsersRecommended=为所有用户安装(&A)（推荐）
PrivilegesRequiredOverrideCurrentUser=仅为当前用户安装(&M)
PrivilegesRequiredOverrideCurrentUserRecommended=仅为当前用户安装(&M)（推荐）

; *** 目录错误
ErrorCreatingDir=无法创建目录“%1”
ErrorTooManyFilesInDir=无法在目录“%1”中创建文件，该目录文件数量已达上限

; *** 通用退出与关于
ExitSetupTitle=退出安装
ExitSetupMessage=安装尚未完成。如果现在退出，UU Lite 远程将不会被安装。%n%n您可以随时再次运行安装程序完成安装。%n%n确定要退出安装吗？
AboutSetupMenuItem=关于安装程序(&A)...
AboutSetupTitle=关于安装程序
AboutSetupMessage=%1 版本 %2%n%3%n%n项目主页：%n%4
AboutSetupNote=
TranslatorNote=

; *** 按钮
ButtonBack=< 上一步(&B)
ButtonNext=下一步(&N) >
ButtonInstall=立即安装(&I)
ButtonOK=确定
ButtonCancel=取消
ButtonYes=是(&Y)
ButtonYesToAll=全部是(&A)
ButtonNo=否(&N)
ButtonNoToAll=全部否(&O)
ButtonFinish=完成(&F)
ButtonBrowse=浏览(&B)...
ButtonWizardBrowse=更改目录(&R)...
ButtonNewFolder=新建文件夹(&M)

; *** 语言选择
SelectLanguageTitle=选择安装语言
SelectLanguageLabel=请选择安装过程中使用的语言。

; *** 通用提示
ClickNext=点击「下一步」继续，或点击「取消」退出安装。
BeveledLabel=UU Lite v3 · 开源低延迟远控
BrowseDialogTitle=选择安装文件夹
BrowseDialogLabel=请在下方列表中选择文件夹，然后点击「确定」。
NewFolderName=新建文件夹

; *** 欢迎页
WelcomeLabel1=欢迎使用 [name] 安装向导
WelcomeLabel2=本向导将在您的电脑上安装 [name/ver]。%n%n• 原生 GPU 硬件编解码与 2K60 显存零拷贝直出%n• QUIC + EasyTier P2P 加密直连，兼容局域网自动发现%n• 支持隐私屏、多屏切换、音频透传与退出即断安全守护%n%n点击「下一步」阅读用户协议并自定义安装选项。

; *** 密码页
WizardPassword=安装密码
PasswordLabel1=此安装程序受密码保护。
PasswordLabel3=请输入密码后点击「下一步」继续（区分大小写）。
PasswordEditLabel=密码(&P)：
IncorrectPassword=密码不正确，请重试。

; *** 用户许可协议页
WizardLicense=用户许可与安全协议
LicenseLabel=请仔细阅读以下协议内容后再继续安装。
LicenseLabel3=请阅读以下《用户许可与安全使用协议》。您必须同意协议条款才能继续安装。
LicenseAccepted=我同意此协议(&A)
LicenseNotAccepted=我不同意此协议(&D)

; *** 信息页
WizardInfoBefore=重要说明
InfoBeforeLabel=请在继续安装前阅读以下重要信息。
InfoBeforeClickLabel=阅读完毕后，点击「下一步」继续。
WizardInfoAfter=使用说明
InfoAfterLabel=请在完成安装前阅读以下说明。
InfoAfterClickLabel=点击「下一步」继续。

; *** 用户信息页
WizardUserInfo=用户信息
UserInfoDesc=请输入您的信息。
UserInfoName=用户名(&U)：
UserInfoOrg=组织(&O)：
UserInfoSerial=序列号(&S)：
UserInfoNameRequired=必须输入用户名。

; *** 选择安装文件夹页
WizardSelectDir=选择安装位置
SelectDirDesc=您希望将 [name] 安装到哪个文件夹？
SelectDirLabel3=安装程序将把 [name] 安装到以下文件夹中（支持直接覆盖升级已有安装并保留原配置）。
SelectDirBrowseLabel=点击「下一步」继续；如需修改安装路径，请点击「更改目录」。
DiskSpaceGBLabel=至少需要 [gb] GB 可用磁盘空间。
DiskSpaceMBLabel=至少需要 [mb] MB 可用磁盘空间。
CannotInstallToNetworkDrive=无法安装到网络驱动器。
CannotInstallToUNCPath=无法安装到 UNC 网络路径。
InvalidPath=请输入包含盘符的完整路径，例如：%n%nC:\Program Files\UULite
InvalidDrive=所选驱动器不存在或无法访问，请重新选择。
DiskSpaceWarningTitle=磁盘空间不足
DiskSpaceWarning=安装至少需要 %1 KB 可用空间，当前所选磁盘仅剩 %2 KB。%n%n是否仍要继续？
DirNameTooLong=文件夹名称或路径过长。
InvalidDirName=文件夹名称无效。
BadDirName32=文件夹名称不能包含以下字符：%n%n%1
DirExistsTitle=目录已存在
DirExists=文件夹：%n%n%1%n%n已经存在，是否覆盖安装到该文件夹？
DirDoesntExistTitle=目录不存在
DirDoesntExist=文件夹：%n%n%1%n%n尚不存在，是否自动创建？

; *** 选择组件页
WizardSelectComponents=选择组件
SelectComponentsDesc=请选择要安装的组件。
SelectComponentsLabel2=勾选您希望安装的组件，完成后点击「下一步」。
FullInstallation=完整安装
CompactInstallation=精简安装
CustomInstallation=自定义安装
NoUninstallWarningTitle=组件已存在
NoUninstallWarning=检测到以下组件已安装：%n%n%1%n%n取消勾选不会卸载现有组件，是否继续？
ComponentSize1=%1 KB
ComponentSize2=%1 MB
ComponentsDiskSpaceGBLabel=当前选择至少需要 [gb] GB 可用磁盘空间。
ComponentsDiskSpaceMBLabel=当前选择至少需要 [mb] MB 可用磁盘空间。

; *** 选择附加任务（开机自启 / 快捷方式 / 覆盖选项）
WizardSelectTasks=安装选项设置
SelectTasksDesc=配置开机自启、快捷方式与升级选项
SelectTasksLabel2=请勾选您希望在安装 [name] 时启用的附加选项，然后点击「下一步」。

; *** 开始菜单文件夹
WizardSelectProgramGroup=选择开始菜单文件夹
SelectStartMenuFolderDesc=快捷方式应放置在哪个开始菜单文件夹？
SelectStartMenuFolderLabel3=安装程序将在以下开始菜单文件夹中创建程序快捷方式。
SelectStartMenuFolderBrowseLabel=点击「下一步」继续；如需更改，请点击「更改目录」。
MustEnterGroupName=请输入文件夹名称。
GroupNameTooLong=文件夹名称或路径过长。
InvalidGroupName=文件夹名称无效。
BadGroupName=文件夹名称不能包含以下字符：%n%n%1
NoProgramGroupCheck2=不创建开始菜单文件夹(&D)

; *** 准备安装摘要页
WizardReady=确认安装信息
ReadyLabel1=一切准备就绪，即将开始在您的电脑上安装 [name]。
ReadyLabel2a=请核对下方配置；点击「立即安装」开始部署，或点击「上一步」修改选项。
ReadyLabel2b=点击「立即安装」开始部署。
ReadyMemoUserInfo=用户信息：
ReadyMemoDir=安装目录：
ReadyMemoType=安装类型：
ReadyMemoComponents=已选组件：
ReadyMemoGroup=开始菜单文件夹：
ReadyMemoTasks=已选附加选项：

; *** 下载与归档
DownloadingLabel2=正在下载文件...
ButtonStopDownload=停止下载(&S)
StopDownload=确定要停止下载吗？
ErrorDownloadAborted=下载已中止
ErrorDownloadFailed=下载失败：%1 %2
ErrorDownloadSizeFailed=获取文件大小失败：%1 %2
ErrorProgress=无效进度：%1 / %2
ErrorFileSize=文件大小无效：预期 %1，实际 %2
ExtractingLabel=正在解压文件...
ButtonStopExtraction=停止解压(&S)
StopExtraction=确定要停止解压吗？
ErrorExtractionAborted=解压已中止
ErrorExtractionFailed=解压失败：%1
ArchiveIncorrectPassword=压缩包密码错误
ArchiveIsCorrupted=压缩包已损坏
ArchiveUnsupportedFormat=不支持的压缩包格式

; *** 多卷磁盘提示
ChangeDiskTitle=需要下一张安装盘
SelectDiskLabel2=请插入安装盘 %1 并点击「确定」。%n%n如果文件位于其他目录，请输入正确路径或点击「浏览」。
PathLabel=路径(&P)：
FileNotInDir2=在“%2”中找不到文件“%1”。请重新选择正确的路径。
SelectDirectoryLabel=请指定下一张安装盘的位置。

; *** 准备阶段
WizardPreparing=准备安装
PreparingDesc=正在准备安装环境，停止旧版服务并释放占用文件...
PreviousInstallNotCompleted=上一次安装或卸载尚未完成，请重启电脑后再运行本安装程序。
CannotContinue=无法继续安装，请点击「取消」退出。
ApplicationsFound=以下程序正在占用需要更新的文件，建议允许安装程序自动关闭它们。
ApplicationsFound2=以下程序正在占用需要更新的文件，建议允许安装程序自动关闭并在完成后重启。
CloseApplications=自动关闭相关程序(&A)
DontCloseApplications=不关闭程序(&D)
ErrorCloseApplications=无法自动关闭所有占用程序，请手动关闭后继续。
PrepareToInstallNeedsRestart=需要重启电脑才能完成安装，是否立即重启？

; *** 安装进度页
WizardInstalling=正在安装 UU Lite 远程
InstallingLabel=正在部署程序文件、配置系统防火墙与后台服务，请稍候...

; *** 安装完成页
FinishedHeadingLabel=[name] 安装完成
FinishedLabelNoIcons=[name] 已成功安装到您的电脑上，后台服务已就绪。
FinishedLabel=[name] 已成功安装到您的电脑上，所有网络与硬件加速组件已就绪。
ClickFinish=点击「完成」退出安装向导。
FinishedRestartLabel=需要重启电脑以完成 [name] 的安装，是否立即重启？
FinishedRestartMessage=需要重启电脑以完成 [name] 的安装。%n%n是否立即重启？
ShowReadmeCheck=查看说明文档
YesRadio=是，立即重启电脑(&Y)
NoRadio=否，稍后手动重启(&N)
RunEntryExec=启动 %1
RunEntryShellExec=查看 %1

; *** 进度状态条文
StatusClosingApplications=正在停止旧版进程与后台服务...
StatusCreateDirs=正在创建安装目录...
StatusExtractFiles=正在释放核心程序与组网组件...
StatusDownloadFiles=正在下载组件...
StatusCreateIcons=正在创建桌面与开始菜单快捷方式...
StatusCreateIniEntries=正在写入配置项...
StatusCreateRegistryEntries=正在配置开机自启与系统注册表...
StatusRegisterFiles=正在注册系统组件...
StatusSavingUninstall=正在写入卸载信息...
StatusRunProgram=正在配置防火墙并启动本地后台服务...
StatusRestartingApplications=正在重启应用程序...
StatusRollback=正在回滚安装更改...

; *** 安装出错与重试
SetupAborted=安装未完成。%n%n请排查原因后重新运行安装程序。
AbortRetryIgnoreSelectAction=请选择操作
AbortRetryIgnoreRetry=重试(&T)
AbortRetryIgnoreIgnore=忽略错误并继续(&I)
AbortRetryIgnoreCancel=取消安装
RetryCancelSelectAction=请选择操作
RetryCancelRetry=重试(&T)
RetryCancelCancel=取消
ErrorInternal2=内部错误：%1
ErrorFunctionFailedNoCode=%1 执行失败
ErrorFunctionFailed=%1 执行失败，错误码 %2
ErrorFunctionFailedWithMessage=%1 执行失败，错误码 %2。%n%3
ErrorExecutingProgram=无法执行文件：%n%1
ErrorRegOpenKey=无法打开注册表项：%n%1\%2
ErrorRegCreateKey=无法创建注册表项：%n%1\%2
ErrorRegWriteKey=无法写入注册表项：%n%1\%2
ErrorIniEntry=无法在“%1”中写入 INI 项。
FileAbortRetryIgnoreSkipNotRecommended=跳过此文件（不推荐）(&S)
FileAbortRetryIgnoreIgnoreNotRecommended=忽略错误并继续（不推荐）(&I)
SourceIsCorrupted=源文件已损坏
SourceDoesntExist=源文件“%1”不存在
SourceVerificationFailed=源文件校验失败：%1
VerificationSignatureDoesntExist=签名文件“%1”不存在
VerificationSignatureInvalid=签名文件“%1”无效
VerificationKeyNotFound=签名文件“%1”使用了未知密钥
VerificationFileNameIncorrect=文件名校验不匹配
VerificationFileTagIncorrect=文件标记校验不匹配
VerificationFileSizeIncorrect=文件大小校验不匹配
VerificationFileHashIncorrect=文件哈希校验不匹配
ErrorDownloading=下载文件时出错：
ErrorExtracting=解压文件时出错：
ExistingFileReadOnly2=目标文件为只读属性，无法直接替换。
ExistingFileReadOnlyRetry=移除只读属性并重试(&R)
ExistingFileReadOnlyKeepExisting=保留现有文件(&K)
ErrorReadingExistingDest=读取现有文件时出错：
FileExistsSelectAction=请选择操作
FileExists2=目标文件已存在。
FileExistsOverwriteExisting=覆盖现有文件(&O)
FileExistsKeepExisting=保留现有文件(&K)
FileExistsOverwriteOrKeepAll=对后续所有冲突执行相同操作(&D)
ExistingFileNewerSelectAction=请选择操作
ExistingFileNewer2=现有文件比安装包中的版本更新。
ExistingFileNewerOverwriteExisting=覆盖现有文件(&O)
ExistingFileNewerKeepExisting=保留现有文件（推荐）(&K)
ExistingFileNewerOverwriteOrKeepAll=对后续所有冲突执行相同操作(&D)
ErrorChangingAttr=修改现有文件属性时出错：
ErrorCreatingTemp=在目标目录创建临时文件时出错：
ErrorReadingSource=读取源文件时出错：
ErrorCopying=复制文件时出错：
ErrorReplacingExistingFile=替换现有文件时出错：
ErrorRestartReplace=重启替换失败：
ErrorRenamingTemp=重命名临时文件时出错：
ErrorRegisterServer=无法注册 DLL/OCX：%1
ErrorRegSvr32Failed=RegSvr32 失败，退出码 %1
ErrorRegisterTypeLib=无法注册类型库：%1

; *** 卸载程序界面
UninstallDisplayNameMark=%1 (%2)
UninstallDisplayNameMarks=%1 (%2, %3)
UninstallDisplayNameMark32Bit=32 位
UninstallDisplayNameMark64Bit=64 位
UninstallDisplayNameMarkAllUsers=所有用户
UninstallDisplayNameMarkCurrentUser=当前用户
ErrorOpeningReadme=无法打开说明文档。
ErrorRestartingComputer=无法自动重启电脑，请手动重启。
UninstallNotFound=文件“%1”不存在，无法卸载。
UninstallOpenError=无法打开文件“%1”，无法卸载。
UninstallUnsupportedVer=卸载日志“%1”格式不受支持，无法卸载。
UninstallUnknownEntry=卸载日志中存在未知条目（%1）。
ConfirmUninstall=确定要彻底卸载 %1 及其后台服务、自启项与防火墙规则吗？
UninstallOnlyOnWin64=此卸载程序仅支持 64 位 Windows。
OnlyAdminCanUninstall=需要管理员权限才能卸载此程序。
UninstallStatusLabel=正在停止服务并卸载 %1，请稍候...
UninstalledAll=%1 已成功从您的电脑上彻底移除。
UninstalledMost=%1 卸载已完成。%n%n部分用户配置或下载目录已保留，如有需要可手动删除。
UninstalledAndNeedsRestart=需要重启电脑以彻底完成 %1 的卸载，是否立即重启？
UninstallDataCorrupted=卸载数据文件“%1”已损坏，无法卸载。
ConfirmDeleteSharedFileTitle=移除共享文件？
ConfirmDeleteSharedFile2=系统提示以下共享文件已不再被其他程序使用，是否一并删除？%n%n若不确定，建议选择「否」。
SharedFileNameLabel=文件名：
SharedFileLocationLabel=位置：
WizardUninstalling=正在卸载 UU Lite 远程
StatusUninstalling=正在卸载 %1...
ShutdownBlockReasonInstallingApp=正在安装 %1。
ShutdownBlockReasonUninstallingApp=正在卸载 %1。

[CustomMessages]
NameAndVersion=%1 %2
AdditionalIcons=快捷方式：
CreateDesktopIcon=创建桌面快捷方式(&D)
CreateStartMenuIcon=创建开始菜单快捷方式(&S)
AutoStartGroup=开机启动：
AutoStartTask=开机自动启动 UU Lite 远程（后台托盘静默待命，同时启用后台服务自启）(&A)
AllowBgTask=开启无人值守后台被控（关闭窗口或开机未登录时仍可被远程控制，适合云电脑/二奶机）(&U)
UpgradeGroup=升级与配置：
ResetConfigTask=重置本地配置（清除原有房间、服务器地址与访问密码，默认保留）(&R)
LaunchProgram=立即启动 UU Lite 远程
UpgradeDetected=检测到本机已安装 UU Lite 远程（版本：%1，目录：%2）。%n您可以直接平滑覆盖升级并保留原配置，也可以重新选择安装文件夹或卸载旧版。
FreshInstallTip=本向导将在您的电脑上安装 UU Lite 远程（64 位原生客户端 + 后台服务）。%n支持自定义安装目录、开机自启托盘待命与桌面/开始菜单快捷方式配置。
ExistingPageTitle=检测到已安装版本
ExistingPageDesc=本机已存在 UU Lite 远程，请选择本次操作方式
ExistingPageSub=当前已安装版本：%1%n当前安装目录：%2%n%n请选择您希望执行的操作，然后点击「下一步」：
ExistingOptOverwrite=覆盖升级当前安装（推荐，沿用原目录并完整保留房间、服务器与密码配置）
ExistingOptChangeDir=覆盖升级并更改安装目录（选择新的文件夹，自动迁移后台服务与防火墙规则）
ExistingOptUninstall=卸载当前已安装的 UU Lite 远程（停止服务并移除本机旧版）
ReadyModeLabel=安装方式：
ReadyModeFresh=全新安装
ReadyModeOverwrite=平滑覆盖升级（原目录，保留原有配置）
ReadyModeOverwriteReset=覆盖安装并重置本地配置（原配置将备份为 config.json.bak）
ReadyModeMigrate=更改目录迁移升级（%1 → %2）
