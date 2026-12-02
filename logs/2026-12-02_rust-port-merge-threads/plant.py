# Plants, in the newest segment of a closed store, what a compactor that died in the
# middle of a copy leaves when it writes the header and advances the allocation position
# before the content: a header with a live object's address and sequence, and zeros.
import struct,sys,collections
db=sys.argv[1]; which=int(sys.argv[2])
f=open(db+'/segs','r+b'); segs=f.read()
SEG=32<<20; n=len(segs)//SEG
objs=collections.defaultdict(list); prov={}; apos={}
for s in range(n):
    base=s*SEG
    alloc_pos,=struct.unpack_from('<I',segs,base+SEG-64)
    prov[s],=struct.unpack_from('<I',segs,base+SEG-32)
    apos[s]=alloc_pos
    pos=0
    while pos+16<=min(alloc_pos,SEG-64):
        addr,=struct.unpack_from('<I',segs,base+pos+2)
        st,=struct.unpack_from('<I',segs,base+pos+12)
        size=st&((1<<25)-1); ty=st>>25
        if size<16 or pos+size>SEG-64: break
        if ty!=2: objs[addr].append((s,pos,size,ty))
        pos+=size
newest=max(prov,key=lambda s:prov[s])
cbs=open(db+'/ptrs/zone.bin','rb').read()
def live(a,c):
    w,=struct.unpack_from('<Q',cbs,a*8)
    return (w&((1<<18)-1))!=0 and ((w>>24)&((1<<38)-1))<<7 == c[0]*SEG+c[1]
single=[(a,c) for a,cs in objs.items() for c in cs if c[3]==15 and live(a,c)]
print(len(single),'live leaf pages')
addr,(s,pos,size,ty)=single[which]
src=s*SEG+pos
dst=newest*SEG+apos[newest]
assert apos[newest]+size<=SEG-64-128
torn=bytearray(size)
torn[0:16]=segs[src:src+16]; torn[0:2]=b'\0\0'
f.seek(dst); f.write(torn)
f.seek(newest*SEG+SEG-64); f.write(struct.pack('<I',apos[newest]+size))
f.close()
print('address',addr,'lives in segment',s,'(provider sequence',prov[s],') at',pos,'; a header with its address and sequence and',size-16,'zero bytes planted in segment',newest,'(provider sequence',prov[newest],') at',apos[newest])
