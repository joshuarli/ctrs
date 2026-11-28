#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>
static double now(void){struct timespec t;clock_gettime(CLOCK_MONOTONIC,&t);return t.tv_sec+t.tv_nsec/1e9;}
int main(int argc,char**argv){
  const char*root=argv[1]; int n=atoi(argv[2]); char p[4096]; char buf[4096]; memset(buf,'x',sizeof buf);
  for(int d=0; d<n/64+1; d++){snprintf(p,sizeof p,"%s/d%d",root,d); mkdir(p,0755);}
  double t0=now();
  for(int i=0;i<n;i++){snprintf(p,sizeof p,"%s/d%d/f%d.js",root,i/64,i);
    int fd=open(p,O_CREAT|O_EXCL|O_WRONLY,0644); if(fd<0){perror("open");return 1;}
    if(write(fd,buf,(i%4000)+100)<0) return 1; close(fd);}
  double t1=now(); struct stat st; int miss=0;
  for(int i=0;i<n;i++){snprintf(p,sizeof p,"%s/d%d/f%d.js",root,i/64,i); if(stat(p,&st)) return 1;
    snprintf(p,sizeof p,"%s/d%d/missing%d",root,i/64,i); if(stat(p,&st)==0) return 1; miss++;}
  double t2=now();
  printf("create+write+close %.1f us/file; stat+missing-stat %.1f us/pair (n=%d)\n",(t1-t0)/n*1e6,(t2-t1)/n*1e6,n);
}
