extern crate fuser;
extern crate libc;
extern crate time;
use fuser::{
    FileAttr, FileType, Filesystem, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry,
    ReplyOpen, Request,
};
use libc::{ENOENT, EPERM};
use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;
use std::time::{Duration,SystemTime};
use std::option::Option;

enum GithubVirtualFileSystemPath {
    RepositoryPath,
    UserPath,
    FilePath,
    None
}
impl GithubVirtualFileSystemPath {
    fn as_str(&self) -> &'static str {
        match self {
            GithubVirtualFileSystemPath::RepositoryPath => "repo",
            GithubVirtualFileSystemPath::UserPath => "user",
            GithubVirtualFileSystemPath::FilePath => "file",
            GithubVirtualFileSystemPath::None => "none",
        }
    }
}

fn is_valid_github_username(username: &str) -> bool {
    if username.is_empty() || username.len() > 39 {
        return false;
    }
    if username.starts_with('-') || username.ends_with('-') {
        return false;
    }
    let mut last_was_hyphen = false;
    for c in username.chars() {
        if c.is_ascii_alphanumeric() {
            last_was_hyphen = false;
        } else if c == '-' {
            if last_was_hyphen {
                return false;
            }
            last_was_hyphen = true;
        } else {
            return false;
        }
    }
    true
}

fn has_controlling_terminal(pid: u32) -> bool {
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", pid)) {
        if let Some(pos) = stat.rfind(')') {
            let rest = &stat[pos+1..];
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() > 4 {
                if let Ok(tty_nr) = parts[4].parse::<i32>() {
                    return tty_nr != 0;
                }
            }
        }
    }
    true
}

fn should_clone_for_process(pid: u32) -> bool {
    if !has_controlling_terminal(pid) {
        return false;
    }
    if let Ok(comm) = std::fs::read_to_string(format!("/proc/{}/comm", pid)) {
        let comm = comm.trim();
        let ignore_list = [
            "ls", "stat", "file", "find", "grep", "rg", "ag", "git",
            "nautilus", "thunar", "dolphin", "pcmanfm", "finder", "explorer",
            "lsd", "exa", "colorls", "tree", "du", "df", "xdg-desktop-por",
            "baloo_file_extr", "tracker-extract", "tracker-miner-f"
        ];
        if ignore_list.contains(&comm) {
            return false;
        }
    }
    true
}

struct InodesTypes {
    usersInodes: HashMap<String, u64>,
    repositoriesInodes: HashMap<String, u64>,
    filesInodes: HashMap<String, u64>,
}
struct GithubVirtualFileSystem {
    repositoriesPerUser: HashMap<String, Vec<String>>,
    inodes: HashMap<String, u64>,
    attrs: HashMap<u64, FileAttr>,
    failed_users: HashSet<String>,
    last_readdir: HashMap<(u32, u64), SystemTime>,
    last_readlinks: HashMap<u32, (SystemTime, usize)>,
}

impl GithubVirtualFileSystem {
    fn new() -> GithubVirtualFileSystem {
        let mut inodes = HashMap::new();
        let mut attrs = HashMap::new();
        let ts = SystemTime::now();
        let attr = FileAttr {
            ino: 1,
            size: 0,
            blocks: 0,
            atime: ts,
            mtime: ts,
            ctime: ts,
            crtime: ts,
            kind: FileType::Directory,
            perm: 0o755,
            nlink: 0,
            uid: 0,
            gid: 0,
            rdev: 0,
            flags: 0,
            blksize: 0,
        };
        attrs.insert(1, attr);
        inodes.insert("/".to_string(), 1);
        GithubVirtualFileSystem {
            repositoriesPerUser: HashMap::new(),
            inodes: inodes,
            attrs: attrs,
            failed_users: HashSet::new(),
            last_readdir: HashMap::new(),
            last_readlinks: HashMap::new(),
        }
    }
    fn getTypeFromPath(fullRepositoryName: &str) -> GithubVirtualFileSystemPath {
        let fullpathSplitted = GithubVirtualFileSystem::parseRepositoryName(&fullRepositoryName);
        let isRoot = fullRepositoryName == "/";
        if isRoot {
            return GithubVirtualFileSystemPath::None
        }
        let isUser = fullpathSplitted.len() == 1;
        if isUser {
            return GithubVirtualFileSystemPath::UserPath
        }
        let isRepo = fullpathSplitted.len() == 2;
        if isRepo {
            return GithubVirtualFileSystemPath::RepositoryPath
        }
        return GithubVirtualFileSystemPath::FilePath
    }
    fn getFilesFromRepo(&self, fullRepositoryName: &str) -> HashMap<String, u64> {
        let inodes = self.getInodesPerType();
        let mut filesFromRepository = HashMap::new();
        let repository = GithubVirtualFileSystem::parseRepositoryName(fullRepositoryName)[1];
        for (pathname, pathInode) in inodes.repositoriesInodes.iter() {
            let fullpathSplitted = GithubVirtualFileSystem::parseRepositoryName(&pathname);
            let fileName = match self.getCurrentPathType(*pathInode).0 {
                GithubVirtualFileSystemPath::UserPath =>  Option::None,
                GithubVirtualFileSystemPath::RepositoryPath => Option::None,
                GithubVirtualFileSystemPath::FilePath => Option::Some(fullpathSplitted),
                GithubVirtualFileSystemPath::None => Option::None,
            };
            match fileName {
                Some(fileName) => {
                    let currentRepository = fileName[1];
                    if currentRepository == repository  {
                        filesFromRepository.insert(pathname.as_str().to_string(), (*pathInode) as u64);
                    }
                },
                None => ()
            }
        }
        return filesFromRepository;
    }
    fn getRepositoriesFromUser(&self, usernameRaw: &str) -> HashMap<String, u64> {
        let hasToParseUserName = usernameRaw.contains("/");
        let username = match hasToParseUserName {
            false => usernameRaw,
            true => GithubVirtualFileSystem::parseRepositoryName(usernameRaw)[0]
        };
        let inodes = self.getInodesPerType();
        let mut repositoriesFromUser = HashMap::new();
        for (pathname, pathInode) in inodes.repositoriesInodes.iter() {
            let fullpathSplitted = GithubVirtualFileSystem::parseRepositoryName(&pathname);
            let repositoryName = match self.getCurrentPathType(*pathInode).0 {
                GithubVirtualFileSystemPath::UserPath =>  Option::None,
                GithubVirtualFileSystemPath::RepositoryPath => Option::Some(fullpathSplitted),
                GithubVirtualFileSystemPath::FilePath =>  Option::None,
                GithubVirtualFileSystemPath::None => Option::None,
            };
            match repositoryName {
                Some(repositoryName) => {
                    if repositoryName[0] == username {
                        repositoriesFromUser.insert(pathname.as_str().to_string(), (*pathInode) as u64);
                    }
                },
                None => ()
            }
        }
        return repositoriesFromUser;
    }
    fn getCurrentPathType(&self, inode: u64) -> (GithubVirtualFileSystemPath, &str) {
        let fullRepositoryName = GithubVirtualFileSystem::findRepositoryNamePerInode(&self.inodes, &inode);
        let pathtype = GithubVirtualFileSystem::getTypeFromPath(fullRepositoryName);
        return (pathtype, fullRepositoryName);
    }
    fn getInodesPerType(&self) -> InodesTypes {
        let mut usersInodes = HashMap::new();
        let mut repositoriesInodes = HashMap::new();
        let mut filesInodes = HashMap::new();
        for (pathname, pathInode) in self.inodes.iter() {
            let _fullpathSplitted = GithubVirtualFileSystem::parseRepositoryName(&pathname);
            match self.getCurrentPathType(*pathInode).0 {
                GithubVirtualFileSystemPath::UserPath => usersInodes.insert(pathname.to_string(), pathInode.to_owned()),
                GithubVirtualFileSystemPath::RepositoryPath =>  repositoriesInodes.insert(pathname.to_string(), pathInode.to_owned()),
                GithubVirtualFileSystemPath::FilePath => filesInodes.insert(pathname.to_string(), pathInode.to_owned()),
                GithubVirtualFileSystemPath::None => Option::None,
            };
        }

        InodesTypes {
            usersInodes,
            repositoriesInodes,
            filesInodes
        }
    }

    fn formatRepositoryName(&self, username: &str, repositoryName: &str) -> String {
        let key = username.to_string() + "/" + &repositoryName.to_string();
        return key;
    }
    fn parseRepositoryName(fullRepositoryName: &str) -> Vec<&str> {
        return fullRepositoryName.split("/").collect();
    }
    fn findRepositoryNamePerInode<'a>(inodes: &'a HashMap<String, u64>, inode: &u64) -> &'a str {
        for (repoName, repoInode) in inodes.iter() {
            if repoInode == inode {
                return repoName;
            }
        }
        return "";
    }
    fn addUser(&mut self, username: &str) -> () {
        let allUsers = self.getInodesPerType().usersInodes;
        let ignoreUsernames = [
            ".git",
            "HEAD",
            ".hg",
            "._.",
            "._.DS_Store",
            ".DS_Store",
            ".hidden"
        ];
        
        if ignoreUsernames.contains(&username) 
            || !is_valid_github_username(username)
            || allUsers.contains_key(username) 
            || self.failed_users.contains(username) 
        {
            return;
        }

        let args = [
            "repo", "list", username, "--json", "name", "--source", "--jq", ".[].name",
        ];

       // println!("args={:?}", args);
        let listOutput = Command::new("gh")
            .args(args)
            .output()
            .expect(format!("Error when running: gh {:?}", args.join(" ").as_str()).as_str());

        if !listOutput.status.success() {
            self.failed_users.insert(username.to_string());
            return;
        }

        let stdout = String::from_utf8(listOutput.stdout).unwrap();
        let result: Vec<String> = stdout.split("\n").map(|s| s.to_string()).collect();
        let mut repositoriesPerUser = HashMap::new();
        repositoriesPerUser.insert(username.to_string(), result);
        self.repositoriesPerUser = repositoriesPerUser;
        let repos = self.repositoriesPerUser.get(username).unwrap();

        let index = self.inodes.len() as u64;
        let userInode: u64 = index + 1;
        let ts = SystemTime::now();
        let userAttr = FileAttr {
            ino: userInode,
            size: username.to_string().len() as u64,
            blocks: 0,
            atime: ts,
            mtime: ts,
            ctime: ts,
            crtime: ts,
            kind: FileType::Directory,
            perm: 0o644,
            nlink: 0,
            uid: 0,
            gid: 0,
            rdev: 0,
            flags: 0,
            blksize: 0,
        };
        self.inodes.insert(username.to_string(), userAttr.ino);
        self.attrs.insert(userInode, userAttr);
        for repoName in repos.iter() {
            if repoName.len() == 0 {
                continue;
            };
            let newInode: u64 = self.inodes.len() as u64 + 1;
            let key = self.formatRepositoryName(username, repoName);
            let ts = SystemTime::now();
            let attr = FileAttr {
                ino: newInode,
                size: repoName.len() as u64,
                blocks: 0,
                atime: ts,
                mtime: ts,
                ctime: ts,
                crtime: ts,
                kind: FileType::Directory,
                perm: 0o644,
                nlink: 0,
                uid: 0,
                gid: 0,
                rdev: 0,
                flags: 0,
                blksize: 0,
            };
            if !self.inodes.contains_key(&key) { self.inodes.insert(key, attr.ino); } ;
            if !self.attrs.contains_key(&newInode) { self.attrs.insert(newInode, attr); } ;
        }
    }
    fn addRepoFiles(&mut self, fullRepositoryName: &str) -> () {
        let userAndRepo: Vec<&str> = GithubVirtualFileSystem::parseRepositoryName(fullRepositoryName);
        let username = userAndRepo[0];
        let repoName =  userAndRepo[1];
        let args = [
            "api", &format!("repos/{}/{}/git/trees/HEAD", username, repoName), "--jq", ".tree[].path"
        ];
       // println!("args={:?}", args);
        let listOutput = Command::new("gh")
            .args(args)
            .output()
            .expect(format!("Error when running: gh {:?}", args.join(" ").as_str()).as_str());
        let stdout = String::from_utf8(listOutput.stdout).unwrap();
        let result: Vec<String> = stdout.split("\n").map(|s| s.to_string()).collect();
        for filename in result {
            if repoName.len() == 0 {
                continue;
            };
            let newInode: u64 = self.inodes.len() as u64 + 1;
            let key = self.formatRepositoryName(username, repoName) + "/" +&filename;
            let ts = SystemTime::now();
            let attr = FileAttr {
                ino: newInode,
                size: repoName.len() as u64,
                blocks: 0,
                atime: ts,
                mtime: ts,
                ctime: ts,
                crtime: ts,
                kind: FileType::Directory,
                perm: 0o644,
                nlink: 0,
                uid: 0,
                gid: 0,
                rdev: 0,
                flags: 0,
                blksize: 0,
            };
            if !self.inodes.contains_key(&key) { self.inodes.insert(key, attr.ino); } ;
            if !self.attrs.contains_key(&newInode) { self.attrs.insert(newInode, attr); } ;
            
        }
    }
}

impl Filesystem for GithubVirtualFileSystem {
    fn getattr(&mut self, _req: &Request, _ino: u64, reply: ReplyAttr) {
       // println!("getattr(ino={})", _ino);
        let ttl = Duration::new(0,0);
        match self.attrs.get(&_ino) {
            Some(attr) => {
                let (currentPathType, fullRepositoryName) = self.getCurrentPathType(_ino);
                let homeUser = match env::home_dir() {
                    Some(path) => path.display().to_string(),
                    None => ".".to_owned(),
                };
                let _pathToPersist = homeUser + &"/.config/gh_mount/".to_owned() + &fullRepositoryName.to_owned();
                let hasToBeASymlink = match currentPathType {
                    GithubVirtualFileSystemPath::RepositoryPath => true,
                    _ => false,
                };
                if hasToBeASymlink {
                    let mut newAttr = attr.clone();
                    newAttr.kind = FileType::Symlink;
                    reply.attr(&ttl, &newAttr);
                } else {
                    let mut newAttr = attr.clone();
                    newAttr.kind = FileType::Directory;
                    reply.attr(&ttl, &newAttr);
                }
            }
            None => {
                reply.error(ENOENT);
            }
        }
    }
    fn readlink(&mut self, _req: &Request, _ino: u64, reply: ReplyData) {
       // println!("readlink(_ino={})", _ino);
        let (currentPathType, fullRepositoryName) = {
            let (path_type, repo_name) = self.getCurrentPathType(_ino);
            (path_type, repo_name.to_string())
        };
        let homeUser = match env::home_dir() {
            Some(path) => path.display().to_string(),
            None => ".".to_owned(),
        };
        let pathToPersist = homeUser + &"/.config/gh_mount/".to_owned() + &fullRepositoryName;

        if let GithubVirtualFileSystemPath::RepositoryPath = currentPathType {
            let pid = _req.pid();
            let parent_name = fullRepositoryName.split("/").next().unwrap_or("");
            let parent_ino = self.inodes.get(parent_name).cloned().unwrap_or(0);

            let now = SystemTime::now();

            let mut is_readdir_scan = false;
            if let Some(&time) = self.last_readdir.get(&(pid, parent_ino)) {
                if let Ok(duration) = now.duration_since(time) {
                    if duration.as_millis() < 1500 {
                        is_readdir_scan = true;
                    }
                }
            }

            let mut is_multi_readlink_scan = false;
            if let Some(record) = self.last_readlinks.get_mut(&pid) {
                if let Ok(duration) = now.duration_since(record.0) {
                    if duration.as_millis() < 1000 {
                        record.1 += 1;
                        if record.1 > 1 {
                            is_multi_readlink_scan = true;
                        }
                    } else {
                        record.1 = 1;
                    }
                }
                record.0 = now;
            } else {
                self.last_readlinks.insert(pid, (now, 1));
            }

            let is_scan = is_readdir_scan || is_multi_readlink_scan;

            let git_dir = Path::new(&pathToPersist).join(".git");
            if !git_dir.exists() && should_clone_for_process(pid) && !is_scan {
                let createPersistPathArgs = [
                    "-p", &pathToPersist
                ];
                Command::new("mkdir")
                    .args(createPersistPathArgs)
                    .output()
                    .expect(format!("Error when running: mkdir {:?}", createPersistPathArgs.join(" ").as_str()).as_str());

                let args = [
                    "repo", "clone", &fullRepositoryName, "--", &pathToPersist
                ];
                Command::new("gh")
                    .args(args)
                    .output()
                    .expect(format!("Error when running: gh {:?}", args.join(" ").as_str()).as_str());
            }
        }

        reply.data(pathToPersist.as_bytes());
    }
    fn open(&mut self, _req: &Request, _ino: u64, _flags: i32, reply: ReplyOpen) {
       // println!("open(_ino={}, _flags={})", _ino, _flags);
        reply.opened(_ino, _flags as u32);
    }
    fn lookup(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
       // println!("lookup(parent={}, name={})", parent, name.to_str().unwrap());

        let _ts = time::now().to_timespec();
        let (currentPathType, fullRepositoryName) = self.getCurrentPathType(parent);
        let inode = match currentPathType {
            GithubVirtualFileSystemPath::UserPath => {
                let mut desiredInode = 0;
                let repositories = self.getRepositoriesFromUser(fullRepositoryName);
                for (repositoryName, inode) in repositories.iter() {
                    let fullpathSplitted = GithubVirtualFileSystem::parseRepositoryName(&repositoryName);
                    let isSameRepo = fullpathSplitted[1].eq(&name.to_str().unwrap().to_string());
                    if !isSameRepo {  continue;   };
                    desiredInode = *inode;
                    break;
                }
                desiredInode
            },
            GithubVirtualFileSystemPath::RepositoryPath => {
                let exampleInode = 0;
                exampleInode
            },
            GithubVirtualFileSystemPath::FilePath => {
                let exampleInode = 0;
                exampleInode
            },
            GithubVirtualFileSystemPath::None => {
                let _repositories = self.getRepositoriesFromUser(fullRepositoryName);
                self.addUser(name.to_str().unwrap());
                let inodesPerTypes = self.getInodesPerType();
                let mut desiredInode = 0;
                for (user, inode) in inodesPerTypes.usersInodes.iter() {
                    let isSameUser = name.to_str().unwrap().to_string().eq(&user.to_owned());
                    if !isSameUser {  continue;   };
                    desiredInode = *inode;
                    break;
                }
                desiredInode
            },
        };
       
        match self.attrs.get(&inode) {
            Some(attr) => {
                let (currentPathType, fullRepositoryName) = self.getCurrentPathType(inode);
                let ttl = Duration::new(0,0);
                let homeUser = match env::home_dir() {
                    Some(path) => path.display().to_string(),
                    None => ".".to_owned(),
                };
                let _pathToPersist = homeUser + &"/.config/gh_mount/".to_owned() + &fullRepositoryName.to_owned();
                let hasToBeASymlink = match currentPathType {
                    GithubVirtualFileSystemPath::UserPath => false,
                    GithubVirtualFileSystemPath::RepositoryPath => true,
                    GithubVirtualFileSystemPath::FilePath => false,
                    GithubVirtualFileSystemPath::None => false,
                };
                if !hasToBeASymlink {
                    let mut newAttr = attr.clone();
                    newAttr.kind = FileType::Directory;
                    reply.entry(&ttl, &newAttr, 0);
                    return;
                }
                let mut newAttr = attr.clone();
                newAttr.kind = FileType::Symlink;
           
                reply.entry(&ttl, &newAttr, 0);
            }
            None => reply.error(ENOENT),
        };
    }
    fn opendir(&mut self, _req: &Request, _ino: u64, _flags: i32, reply: ReplyOpen) {
       // println!("opendir(ino={}, _flags={})", _ino, _flags);

        reply.opened(_ino, _flags as u32);
    }
    fn readdir(
        &mut self,
        _req: &Request,
        _ino: u64,
        _fh: u64,
        _offset: i64,
        mut reply: ReplyDirectory,
    ) {
       // println!("readdir(ino={}, _fh={}, _offset={})", _ino, _fh, _offset);
        let pid = _req.pid();
        self.last_readdir.insert((pid, _ino), SystemTime::now());
        let (currentPathType, fullRepositoryName) = self.getCurrentPathType(_ino);

        let mut entries = Vec::new();
        entries.push((_ino, FileType::Directory, ".".to_string()));
        entries.push((_ino, FileType::Directory, "..".to_string()));

        match currentPathType {
            GithubVirtualFileSystemPath::UserPath => {
                let repositories = self.getRepositoriesFromUser(fullRepositoryName);
                let mut repo_entries: Vec<(u64, FileType, String)> = repositories
                    .iter()
                    .map(|(repositoryName, inode)| {
                        let fullpathSplitted = GithubVirtualFileSystem::parseRepositoryName(&repositoryName);
                        (*inode, FileType::Symlink, fullpathSplitted[1].to_string())
                    })
                    .collect();
                repo_entries.sort_by(|a, b| a.2.cmp(&b.2));
                entries.extend(repo_entries);
            },
            GithubVirtualFileSystemPath::RepositoryPath => {
                let files = self.getFilesFromRepo(fullRepositoryName);
                let mut file_entries: Vec<(u64, FileType, String)> = files
                    .iter()
                    .map(|(filename, inode)| (*inode, FileType::Directory, filename.clone()))
                    .collect();
                file_entries.sort_by(|a, b| a.2.cmp(&b.2));
                entries.extend(file_entries);
            },
            GithubVirtualFileSystemPath::FilePath => {},
            GithubVirtualFileSystemPath::None => {
                reply.error(EPERM);
                return;
            },
        };

        for (i, entry) in entries.iter().enumerate().skip(_offset as usize) {
            if reply.add(entry.0, (i + 1) as i64, entry.1, &Path::new(&entry.2)) {
                break;
            }
        }
        reply.ok();
    }
    fn access(&mut self, _req: &Request, _ino: u64, _mask: i32, reply: ReplyEmpty) {
       // println!("access(ino={}, _mask={})", _ino, _mask);
        reply.ok()
    }
}

fn main() {
    let mountpoint = match env::args().nth(1) {
        Some(path) => path,
        None => {
           // println!("Usage: {} <MOUNTPOINT>", env::args().nth(0).unwrap());
            return;
        }
    };
    let fs = GithubVirtualFileSystem::new();

    fuser::mount2(fs, &mountpoint, &[]);
}
