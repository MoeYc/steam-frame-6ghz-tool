build工程改进：
1、新增justfile在根目录，支持以下命令：
    - just build：识别当前机器是windows还是macos，是macos走macos脚本，是windows走windows构建脚本，都输出到dist/steam-frame-6ghz-tool-v{version}.exe作为产物，脚本放到scripts/packaging/*
    - just up-version {type}：type可以是major/minor/patch，脚本放到scripts/up-version.sh
      这个up-version的功能会找到所有需要提升版本的地方，把版本更新。
2、更新github cicd workflow文件，按如下要求来：
  触发条件为：
    on:
      workflow_dispatch:
        inputs:
          version:
            description: "Release version in x.y.z format, for example: 1.0.0. Do not include v."
            required: true
            type: string
          prerelease:
            description: "Mark this release as a prerelease for testing."
            required: false
            default: false
            type: boolean
  其中version后续会用来和现在仓库里的代码版本做验证比对，prerelease管最后发到github release是否是prerelease。
  cicd流程：
    1、先准备代码、rust环境、要有rust-cache，准备just。
    2、再校验版本，确保填入版本和项目里的版本一致再放行下一步，否则终止。
    3、build，产物gh release发布，标题为 v{VERSION} ，比如 v1.0.0 ，notes为空，附带 steam-frame-6ghz-tool-v{version}.exe 这个作为 release 内容，prerelease由上面用户input的决定。
  在改cicd的时候，注意看看他原来github action文件里面有没有同样需要我们注意的东西，比如没有就不行的那种步骤，他也不一定就是最佳实践，如果他那些步骤不是最佳实践你把必要步骤拿过来做成最佳实践。
